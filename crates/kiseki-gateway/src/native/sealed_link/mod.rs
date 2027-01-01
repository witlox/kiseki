//! The sealed link (ADR-056): a connection without TLS, over which a client fetches the sealed
//! pieces of an object for a ticket that it got, with their keys, over TLS. Nothing else goes
//! over it (`I-NG29`).
//!
//! It takes any stream of bytes and where it comes from. Here that is TCP. On a cxi network it
//! would be the card's. That is not built: this was tested over TCP, and never ran on cxi.

pub mod limits;
pub mod tickets;

mod check;

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kiseki_common::ids::OrgId;
use kiseki_proto::attestation::{sent_within, Answer, CxiAttestationEnvelope, Head, Ticket};
use parking_lot::Mutex;
use rustls::server::danger::ClientCertVerifier;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::oneshot;
use tokio::time::timeout;

use check::{check, Fault};
use limits::{host, Attempt, Limits, Refusal, Sources};
use tickets::{Kept, Tickets, GOOD_FOR};

use super::san_interceptor::AuditSink;

/// For the part of the first message that has the ticket. An honest client sends it at once.
const HEAD_WITHIN: Duration = Duration::from_secs(1);
/// For the rest of it.
const REST_WITHIN: Duration = Duration::from_secs(5);
/// What a client sends after it was refused is read for so long, so that it gets the answer.
const DRAIN_FOR: Duration = Duration::from_millis(500);
/// Who has not shown a ticket yet: of one host, and in all.
const SILENT_OF_A_HOST: usize = 32;
const SILENT: usize = 256;

/// What is counted. Each is registered by whoever makes the link.
#[derive(Clone)]
pub struct Counters {
    /// By `reason`: what the limits refused.
    pub throttled: prometheus::IntCounterVec,
    /// By `reason`: what else was refused.
    pub refused: prometheus::IntCounterVec,
    /// Checks that wait.
    pub waiting: prometheus::IntGauge,
    /// How long a check takes.
    pub checked_in: prometheus::Histogram,
}

/// A node's sealed link.
pub struct SealedLink {
    tickets: Arc<Tickets>,
    sources: Arc<Sources>,
    verifier: Arc<dyn ClientCertVerifier>,
    audit: Arc<dyn AuditSink>,
    counters: Option<Counters>,
    silent: Mutex<Silent>,
    /// Where clients are told to connect.
    address: String,
}

/// Connections that have not shown a good ticket, the oldest first. To drop one ends it.
#[derive(Default)]
struct Silent {
    next: u64,
    connected: VecDeque<(u64, IpAddr, oneshot::Sender<()>)>,
}

/// Why a connection ends.
enum Ends {
    /// It is over, or did not show a ticket.
    Silently,
    With(Answer),
}

impl From<std::io::Error> for Ends {
    fn from(_: std::io::Error) -> Self {
        Self::Silently
    }
}

impl From<tokio::time::error::Elapsed> for Ends {
    fn from(_: tokio::time::error::Elapsed) -> Self {
        Self::Silently
    }
}

impl SealedLink {
    /// `address` is what clients are told. Who shows a certificate is judged by `verifier`, and
    /// what is refused then goes to `audit`. `room`: how many bytes the answers may take that are
    /// not fetched yet.
    #[must_use]
    pub fn new(
        address: String,
        verifier: Arc<dyn ClientCertVerifier>,
        audit: Arc<dyn AuditSink>,
        limits: Limits,
        room: u64,
    ) -> Self {
        Self {
            tickets: Tickets::new(room),
            sources: Sources::new(limits),
            verifier,
            audit,
            counters: None,
            silent: Mutex::default(),
            address,
        }
    }

    /// Counts there.
    #[must_use]
    pub fn counting(self, counters: Counters) -> Self {
        Self {
            counters: Some(counters),
            ..self
        }
    }

    pub(super) fn address(&self) -> &str {
        &self.address
    }

    pub(super) fn tickets(&self) -> &Arc<Tickets> {
        &self.tickets
    }

    /// Serves who connects to `listener`, for as long as the node runs.
    pub async fn run(self: Arc<Self>, listener: tokio::net::TcpListener) {
        loop {
            let (stream, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(e) => {
                    tracing::warn!(error = %e, "sealed link: accept failed");
                    // Out of file descriptors, as a rule.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            if let Err(e) = stream.set_nodelay(true) {
                tracing::debug!(error = %e, "sealed link: TCP_NODELAY");
            }
            let link = Arc::clone(&self);
            // Before the next one is taken, so the oldest is the one that came first.
            let silent = self.is_silent(peer.ip());
            tokio::spawn(async move { link.serve(stream, peer, silent).await });
        }
    }

    /// One more that has not shown a ticket. If there are too many, the oldest goes, so who
    /// says nothing shuts nobody out.
    fn is_silent(&self, address: IpAddr) -> (u64, oneshot::Receiver<()>) {
        let address = host(address);
        let (goes_on, ended) = oneshot::channel();
        let mut silent = self.silent.lock();
        let of_host = |(_, of, _): &(u64, IpAddr, _)| *of == address;
        if silent.connected.iter().filter(|one| of_host(one)).count() >= SILENT_OF_A_HOST {
            let oldest = silent.connected.iter().position(of_host);
            oldest.map(|at| silent.connected.remove(at));
        }
        if silent.connected.len() >= SILENT {
            silent.connected.pop_front();
        }
        let id = silent.next;
        silent.next += 1;
        silent.connected.push_back((id, address, goes_on));
        (id, ended)
    }

    /// One connection of `peer`, to its end.
    async fn serve<S>(&self, mut stream: S, peer: SocketAddr, silent: (u64, oneshot::Receiver<()>))
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let (id, ended) = silent;
        // Who is turned away counts among the silent until the connection is over, or strangers
        // could have any number of them.
        let mut is_counted = false;
        let begins = async {
            let begun = self.begins(&mut stream, peer).await;
            if let Err(Ends::With(answer)) = begun {
                is_counted = true;
                tell(&mut stream, answer).await;
            }
            begun.ok()
        };
        // What has come counts, also if the connection was pushed out before this began.
        let begun = tokio::select! {
            biased;
            begun = begins => begun,
            _ = ended => {
                if !is_counted {
                    self.count_refused("pushed_out");
                }
                None
            }
        };
        self.silent.lock().connected.retain(|(of, ..)| *of != id);
        if let Some((head, tenant, attempt)) = begun {
            let served = self.serves(&mut stream, peer, (head, tenant, attempt));
            if let Err(Ends::With(answer)) = served.await {
                tell(&mut stream, answer).await;
            }
        }
    }

    /// Up to where it has shown a good ticket, and is an attempt of its source.
    async fn begins<S: AsyncRead + Unpin>(
        &self,
        stream: &mut S,
        peer: SocketAddr,
    ) -> Result<(Head, OrgId, Attempt), Ends> {
        let mut head = [0; Head::LEN];
        let Ok(Ok(_)) = timeout(HEAD_WITHIN, stream.read_exact(&mut head)).await else {
            self.count_refused("silent");
            return Err(Ends::Silently);
        };
        let head = Head::read(&head).ok_or_else(|| self.refused("version", Answer::Refused))?;
        let tenant = self.whose(&head.nonce)?;
        let attempt = self.sources.attempt(peer.ip(), tenant, &head);
        let attempt = attempt.map_err(|why| self.throttled(why))?;
        Ok((head, tenant, attempt))
    }

    async fn serves<S>(
        &self,
        stream: &mut S,
        peer: SocketAddr,
        (head, tenant, attempt): (Head, OrgId, Attempt),
    ) -> Result<(), Ends>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let mut rest = vec![0; head.rest().ok_or(Ends::With(Answer::Refused))?];
        let all = timeout(REST_WITHIN, stream.read_exact(&mut rest)).await;
        let sent = match all {
            Ok(Ok(_)) => CxiAttestationEnvelope::read(&head, &rest),
            _ => None,
        };
        let Some(sent) = sent else {
            attempt.failed();
            return Err(self.refused("incomplete", Answer::Refused));
        };
        let valid_until = {
            let turn = attempt.turn(&head);
            self.count_waiting();
            let turn = turn.await;
            self.count_waiting();
            let _turn = turn.map_err(|why| self.throttled(why))?;
            match self.holds(sent, tenant).await {
                Ok(until) => until,
                Err(why) => {
                    attempt.failed();
                    return Err(self.does_not_hold(&why, peer));
                }
            }
        };
        attempt.succeeded();
        let mut ticket = head.nonce;
        loop {
            let kept = self.tickets.take(&ticket, tenant);
            // Another link was faster, or the check took too long.
            let kept = kept.ok_or_else(|| self.refused("unknown_ticket", Answer::Unknown))?;
            send(stream, kept).await?;
            timeout(GOOD_FOR, stream.read_exact(&mut ticket)).await??;
            if valid_until <= now_ms() {
                return Err(self.refused("expired", Answer::Refused));
            }
            if self.whose(&ticket)? != tenant {
                return Err(self.does_not_hold(&Fault::OthersTicket, peer));
            }
        }
    }

    fn whose(&self, ticket: &Ticket) -> Result<OrgId, Ends> {
        let tenant = self.tickets.whose(ticket);
        tenant.ok_or_else(|| self.refused("unknown_ticket", Answer::Unknown))
    }

    /// Until when the certificate is valid.
    async fn holds(&self, sent: CxiAttestationEnvelope, tenant: OrgId) -> Result<u64, Fault> {
        let verifier = Arc::clone(&self.verifier);
        let timer = self.counters.as_ref().map(|to| to.checked_in.start_timer());
        let checked = move || check(&verifier, &sent, tenant, SystemTime::now());
        let checked = tokio::task::spawn_blocking(checked).await;
        drop(timer);
        // One that made the check panic does not hold.
        checked.unwrap_or(Err(Fault::Chain))
    }

    fn does_not_hold(&self, why: &Fault, peer: SocketAddr) -> Ends {
        if let Some(reason) = why.on_record() {
            let peer = peer.ip().to_string();
            self.audit
                .emit_security_failure_at(reason, "sealed-link", &peer);
        }
        self.refused(why.label(), Answer::Refused)
    }

    fn refused(&self, reason: &str, answer: Answer) -> Ends {
        self.count_refused(reason);
        Ends::With(answer)
    }

    fn count_refused(&self, reason: &str) {
        if let Some(to) = &self.counters {
            to.refused.with_label_values(&[reason]).inc();
        }
    }

    fn throttled(&self, why: Refusal) -> Ends {
        if let Some(to) = &self.counters {
            to.throttled.with_label_values(&[why.label()]).inc();
        }
        Ends::With(if why == Refusal::Oversize {
            Answer::Refused
        } else {
            Answer::NotNow
        })
    }

    fn count_waiting(&self) {
        if let Some(to) = &self.counters {
            to.waiting.set(i64::from(self.sources.waiting()));
        }
    }
}

/// The last word on a connection.
async fn tell<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S, answer: Answer) {
    let told = async {
        stream.write_all(&[answer as u8]).await?;
        stream.shutdown().await?;
        // What is not read when a connection is closed can take the answer with it.
        let mut rest = stream.take(64 << 10);
        tokio::io::copy(&mut rest, &mut tokio::io::sink()).await
    };
    let _ = timeout(DRAIN_FOR, told).await;
}

/// The pieces, one after another. How long each is, the client knows.
async fn send<S: AsyncWrite + Unpin>(stream: &mut S, kept: Kept) -> Result<(), Ends> {
    let bytes: u64 = kept.pieces.iter().map(|piece| piece.len() as u64).sum();
    let sent = async {
        stream.write_all(&[Answer::Taken as u8]).await?;
        for piece in &kept.pieces {
            stream.write_all(piece).await?;
        }
        stream.flush().await
    };
    Ok(timeout(sent_within(bytes), sent).await??)
}

fn now_ms() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(u64::MAX, |now| {
        u64::try_from(now.as_millis()).unwrap_or(u64::MAX)
    })
}

#[cfg(test)]
mod tests;
