//! ADR-059 D3, for NFS: a connection, who asks on it, and how it ends.
//!
//! Who asks is judged anew at each call. A client whose certificate is over is not served:
//! Linux connects again by itself, and brings the certificate that there is then. It does so
//! without a pause, takes an alert for "permission denied", and may lose an answer to a
//! reset. So a connection ends late and in order.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kiseki_common::ids::OrgId;
use kiseki_common::rights::Requester;
use kiseki_transport::nfs_pass::{shown_pass, ShownPass};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::OwnedSemaphorePermit;

use crate::nfs4_state::{Bound, Key, ShownAs, Way};
use crate::nfs_gss::{unix_seconds, Asked, Call, Gss, Ticket, RPCSEC_GSS};
use crate::nfs_opening::{InTheClear, Opening, AUTH_BADCRED, AUTH_TLS, AUTH_TOOWEAK, NFS_PROGRAM};
use crate::nfs_pass::{NfsTls, NoPass, Passes};
use crate::nfs_xdr::{
    auth_error, auth_sys_uid, encode_reply_accepted, read_rm_message_async, write_rm_message_async,
    RpcCallHeader, XdrReader, XdrWriter,
};
use crate::places::{Places, Source, OF_AN_ADDRESS};

/// Before a client that is not served any more may connect again.
const PAUSE: Duration = Duration::from_secs(5);
/// How long what still arrives is read after the end was said.
const DRAIN: Duration = Duration::from_secs(2);
/// How long a call may take to arrive once it has begun, and an answer to be taken.
const ONE_CALL: Duration = Duration::from_secs(60);
/// What is kept of a call that will be told "later": all that this answer needs.
const HEAD: usize = 2048;
/// How often it is tried again to judge a client that asks nothing.
const JUDGE_AGAIN: Duration = Duration::from_secs(10);
/// How often a log may say that clients are not served.
const TELL_EVERY: Duration = Duration::from_secs(10);
/// So long before a certificate is over, the connection ends when nothing is asked.
const LAST_MS: u64 = 60_000;

/// Who asks, and how the call came.
pub(crate) struct Caller {
    pub(crate) who: Requester,
    /// What the client calls them, if that is known.
    pub(crate) own_uid: Option<u32>,
    pub(crate) way: Way,
}

/// The files that a listener serves.
pub(crate) trait Service: Send + Sync {
    /// The lowest version of NFS that it speaks. The highest is 4.
    const LOWEST: u32;

    /// Whose they are.
    fn tenant(&self) -> OrgId;

    /// The answer to what may be asked before there is TLS, if it is that. `tickets`: a
    /// client may show them.
    fn in_the_clear(&self, _: &RpcCallHeader, _: &[u8], _tickets: bool) -> Option<Vec<u8>> {
        None
    }

    /// The answer to a call that is the same for everybody, if it is one.
    fn for_everybody(&self, _: &RpcCallHeader, _: &[u8], _tickets: bool) -> Option<Vec<u8>> {
        None
    }

    /// The answer to the call `message` of `by`: a procedure of NFS that is not NULL.
    fn answer(
        &self,
        header: &RpcCallHeader,
        message: &[u8],
        by: Caller,
    ) -> impl Future<Output = Vec<u8>> + Send;
}

/// What a listener does with those who connect.
pub(crate) struct Door {
    tls: Option<Secured>,
    refused: Refused,
}

/// Those who are not served.
struct Refused {
    /// Each holds a connection for [`PAUSE`]. Anybody can be one.
    places: Places<Source>,
    /// When it was last said, and of how many it was not said since.
    said: Mutex<(Option<Instant>, u64)>,
}

impl Refused {
    /// Say it, but not for each: a client comes back every few seconds. A pass is somebody's,
    /// and is not said (I-Acc8).
    fn say(&self, peer: SocketAddr, why: &dyn std::fmt::Display) {
        let others = {
            let mut said = self.said.lock().unwrap_or_else(PoisonError::into_inner);
            if said.0.is_some_and(|at| at.elapsed() < TELL_EVERY) {
                said.1 += 1;
                return;
            }
            std::mem::replace(&mut *said, (Some(Instant::now()), 0)).1
        };
        tracing::warn!(%peer, %why, others, "NFS: a client is not served");
    }
}

impl Door {
    pub(crate) fn new(tls: Option<NfsTls>) -> Self {
        let tls = tls.map(|tls| Secured {
            opening: Opening::new(&tls.config),
            passes: tls.passes,
            gss: tls.gss,
        });
        let refused = Refused {
            places: Places::new(OF_AN_ADDRESS),
            said: Mutex::default(),
        };
        Self { tls, refused }
    }

    /// Serve whoever has connected, until one of the two ends it.
    pub(crate) async fn serve<S: Service>(&self, stream: TcpStream, peer: SocketAddr, files: &S) {
        // NFS is many short answers. Nagle's algorithm would hold them back for the client's
        // delayed ACK of 40 ms.
        let _ = stream.set_nodelay(true);
        let ended = if let Some(Secured {
            opening,
            passes,
            gss,
        }) = &self.tls
        {
            let gss = gss.as_ref();
            let clear: InTheClear<'_> =
                &|header, message, tickets| files.in_the_clear(header, message, tickets);
            let (stream, place) = match opening
                .open(stream, peer, clear, gss.map(Arc::as_ref))
                .await
            {
                Ok(Some(open)) => open,
                Ok(None) => return,
                Err(e) => {
                    self.refused
                        .say(peer, &format_args!("no TLS connection: {e}"));
                    return;
                }
            };
            let certificates = stream.get_ref().1.peer_certificates();
            let shown = certificates.and_then(|all| all.first()).map(Shown::by);
            // The handshake lets nobody through without one.
            let shown = shown.unwrap_or(Shown::Wrong);
            let mut connection = Connection::new(stream, shown, passes.as_ref());
            connection.gss = gss;
            connection.unjudged = Some(place);
            connection.refused = Some((&self.refused, peer));
            connection.serve(files).await
        } else {
            let passes = &crate::nfs_pass::NoPasses;
            Connection::new(stream, Shown::Nothing, passes)
                .serve(files)
                .await
        };
        if let Err(e) = ended {
            tracing::debug!(error = %e, %peer, "NFS connection ended");
        }
    }
}

/// What a listener with TLS has: how it opens a connection, and where passes and tickets are
/// judged.
struct Secured {
    opening: Opening,
    passes: Arc<dyn Passes>,
    gss: Option<Arc<Gss>>,
}

/// What a client showed when it connected.
enum Shown {
    /// There is no TLS.
    Nothing,
    /// A certificate that the cluster's authority signed: of the tenant, and nobody in it.
    Certificate {
        until_ms: u64,
        /// See [`Way::key`].
        key: Option<Key>,
        /// Several people may ask on this connection, each with a ticket.
        bound: Arc<Bound>,
    },
    /// One of its own, with a pass.
    Pass(ShownPass),
    /// One that means to have a pass. The handshake lets none of them through.
    Wrong,
}

impl Shown {
    fn by(certificate: &rustls::pki_types::CertificateDer<'_>) -> Self {
        match shown_pass(certificate) {
            Some(Ok(pass)) => Self::Pass(pass),
            Some(Err(_)) => Self::Wrong,
            None => Self::Certificate {
                // One that does not say it is over.
                until_ms: kiseki_transport::roles::valid_until_ms(certificate).unwrap_or(0),
                key: kiseki_transport::nfs_pass::certificate_key_hash(certificate),
                bound: Arc::default(),
            },
        }
    }
}

/// Who asks.
enum By {
    Somebody(Requester),
    /// This node can't tell now.
    Later,
    /// Somebody who is not served, or not any more.
    Over(&'static str),
}

/// What becomes of a call.
enum Done {
    Answer(Vec<u8>),
    /// Whoever asks is not served any more.
    Over(&'static str),
    /// It is not answered, and the connection ends, so that the client sends it anew.
    Dropped,
}

struct Connection<'a, S> {
    stream: S,
    shown: Shown,
    passes: &'a dyn Passes,
    /// Where tickets are taken. Without TLS, nowhere.
    gss: Option<&'a Arc<Gss>>,
    /// When it is over, once that is known, and when the connection ends before that.
    ends_ms: Option<(u64, Option<u64>)>,
    /// What the client calls whoever its pass names.
    own_uid: Option<u32>,
    /// The place that it has among those that nobody has judged yet.
    unjudged: Option<OwnedSemaphorePermit>,
    refused: Option<(&'a Refused, SocketAddr)>,
}

impl<'a, S: AsyncRead + AsyncWrite + Unpin + Send> Connection<'a, S> {
    fn new(stream: S, shown: Shown, passes: &'a dyn Passes) -> Self {
        Self {
            stream,
            shown,
            passes,
            gss: None,
            ends_ms: None,
            own_uid: None,
            unjudged: None,
            refused: None,
        }
    }

    async fn serve<F: Service>(mut self, files: &F) -> io::Result<()> {
        // Its end is known before it asks for anything.
        if let By::Over(why) = self.who(files.tenant()).await {
            return self.refuse(why).await;
        }
        loop {
            let first = match self.next().await? {
                Next::Call(first) => Some(first),
                Next::Quiet => None,
                Next::Gone => return Ok(()),
                Next::End => return self.end().await,
            };
            if self.unjudged.is_some() {
                if let By::Over(why) = self.who(files.tenant()).await {
                    return self.refuse(why).await;
                }
            }
            let Some(first) = first else { continue };
            // What nobody knows yet whose it is is not kept, and so not done.
            let later = self.unjudged.is_some();
            let Some(message) = self.call(first, later).await? else {
                return Ok(());
            };
            let reader = &mut XdrReader::new(&message);
            let (header, flavor) = RpcCallHeader::decode_with_flavor(reader)?;
            if self.ends_ms.is_some_and(|(until, _)| until <= now_ms()) {
                return self.refuse("its certificate is over").await;
            }
            let done = match flavor {
                // There is TLS already, or none on this listener (RFC 9289 §4.1).
                AUTH_TLS => Done::Answer(auth_error(header.xid, AUTH_BADCRED)),
                RPCSEC_GSS => self.in_a_context(files, &header, &message).await,
                _ => self.as_shown(files, &header, &message).await,
            };
            let answer = match done {
                Done::Answer(answer) => answer,
                Done::Over(why) => return self.refuse(why).await,
                Done::Dropped => return self.end().await,
            };
            let write = write_rm_message_async(&mut self.stream, &answer);
            in_time(write).await?;
        }
    }

    /// What becomes of a call of whoever the connection shows.
    async fn as_shown<F: Service>(
        &mut self,
        files: &F,
        header: &RpcCallHeader,
        message: &[u8],
    ) -> Done {
        if let Some(answer) = self.for_everybody(files, header, message).await {
            return Done::Answer(answer);
        }
        let who = if self.unjudged.is_some() {
            By::Later
        } else {
            self.who(files.tenant()).await
        };
        self.hear_uid(header, message);
        let way = self.way(None);
        self.done(files, header, message, (who, self.own_uid, way))
            .await
    }

    /// The same for one of whoever a Kerberos ticket names (ADR-059 D3).
    async fn in_a_context<F: Service>(
        &mut self,
        files: &F,
        header: &RpcCallHeader,
        message: &[u8],
    ) -> Done {
        let tenant = files.tenant();
        let weak = || Done::Answer(auth_error(header.xid, AUTH_TOOWEAK));
        let Some(gss) = self.gss else {
            return weak();
        };
        if self.unjudged.is_some() {
            // Not all of the call is here, so it cannot be said to its owner either.
            return Done::Over("this node cannot tell now whether its pass counts");
        }
        let now = unix_seconds();
        let call = match gss.asked(tenant, header, message, now).await {
            Asked::Call(call) => call,
            Asked::Answer(answer) => return Done::Answer(answer),
            Asked::Again => return Done::Dropped,
        };
        let answer = if gss.end(&call) {
            self.for_everybody(files, header, message).await
        } else if let Some(plain) = call.plain.as_deref() {
            if let Some(answer) = self.for_everybody(files, header, plain).await {
                Some(answer)
            } else {
                let shown = self.who(tenant).await;
                let pass = match &shown {
                    By::Somebody(shown) => shown.identity(),
                    _ => None,
                };
                if pass.is_some_and(|pass| !call.is_of(pass)) {
                    return weak();
                }
                let mut way = self.way(None);
                let who = match shown {
                    By::Somebody(shown) => match gss.who(&call, now).await {
                        // A pass knows the groups, and lasts for its own time.
                        Ok(_) if shown.identity().is_some() => By::Somebody(shown),
                        Ok(who) => {
                            way = self.way(Some(call.ticket()));
                            By::Somebody(who)
                        }
                        Err(NoPass::Over) => return Done::Answer(Call::refused(header.xid)),
                        Err(NoPass::Unavailable) => By::Later,
                    },
                    other => other,
                };
                // A ticket says no number, and what the client says of itself is not in this call.
                match self.done(files, header, plain, (who, None, way)).await {
                    Done::Answer(answer) => Some(answer),
                    other => return other,
                }
            }
        } else {
            return call.unreadable(header.xid).map_or_else(weak, Done::Answer);
        };
        let answer = answer.and_then(|answer| call.answer(&answer));
        answer.map_or(Done::Dropped, Done::Answer)
    }

    /// The answer to a call that is the same for everybody, if it is one.
    async fn for_everybody<F: Service>(
        &self,
        files: &F,
        header: &RpcCallHeader,
        message: &[u8],
    ) -> Option<Vec<u8>> {
        if let Some(answer) = known::<F>(header) {
            return Some(answer);
        }
        if header.program == NFS_PROGRAM {
            return None;
        }
        let tickets = match self.gss {
            // One tries what a list names, and does without what it does not name.
            Some(gss) => gss.has_realm().await.unwrap_or(true),
            None => false,
        };
        files.for_everybody(header, message, tickets)
    }

    /// How a call came, of whom `ticket` names if there is one.
    fn way(&self, ticket: Option<Arc<Ticket>>) -> Way {
        let (key, bound) = match &self.shown {
            Shown::Certificate { key, bound, .. } => (*key, Some(Arc::clone(bound))),
            _ => (None, None),
        };
        Way {
            shown: match &self.shown {
                Shown::Nothing => ShownAs::Nothing,
                Shown::Certificate { .. } => ShownAs::Certificate,
                Shown::Pass(_) | Shown::Wrong => ShownAs::Pass,
            },
            bound,
            // Whom a ticket names is known by that.
            key: key.filter(|_| ticket.is_none()),
            gss: self.gss.cloned(),
            ticket,
            at: unix_seconds(),
        }
    }

    async fn done<F: Service>(
        &self,
        files: &F,
        header: &RpcCallHeader,
        message: &[u8],
        (who, own_uid, way): (By, Option<u32>, Way),
    ) -> Done {
        Done::Answer(match who {
            By::Somebody(who) => {
                let by = Caller { who, own_uid, way };
                files.answer(header, message, by).await
            }
            By::Later if header.version == 4 => crate::nfs4_server::later(header, message),
            By::Later => crate::nfs3_server::later(header),
            By::Over(why) => return Done::Over(why),
        })
    }

    /// Who asks, by what holds now.
    async fn who(&mut self, tenant: OrgId) -> By {
        let (who, until_ms) = match &self.shown {
            Shown::Nothing => return By::Somebody(Requester::unidentified(tenant)),
            Shown::Certificate { until_ms, .. } => (Requester::unidentified(tenant), *until_ms),
            Shown::Pass(pass) => match self.passes.judge(tenant, pass).await {
                Ok((who, until)) if who.tenant() == tenant => (who, until.saturating_mul(1000)),
                Ok(_) | Err(NoPass::Over) => {
                    return By::Over("its pass is over, or none that this cluster gave")
                }
                Err(NoPass::Unavailable) => return By::Later,
            },
            Shown::Wrong => return By::Over("its certificate cannot be read"),
        };
        let now = now_ms();
        if until_ms <= now {
            return By::Over("its certificate is over");
        }
        let quiet = until_ms.saturating_sub(LAST_MS);
        self.ends_ms
            .get_or_insert((until_ms, (quiet > now).then_some(quiet)));
        self.unjudged = None;
        By::Somebody(who)
    }

    /// The client's number for whom its pass names: that of the first call that is not root's.
    /// Linux makes the first calls of a mount as root, whoever uses it then. `NFSv4` has names.
    fn hear_uid(&mut self, header: &RpcCallHeader, message: &[u8]) {
        let settled = self.own_uid.is_some_and(|uid| uid != 0);
        if header.version == 3 && matches!(self.shown, Shown::Pass(_)) && !settled {
            self.own_uid = auth_sys_uid(message).or(self.own_uid);
        }
    }

    /// What comes next.
    async fn next(&mut self) -> io::Result<Next> {
        let mut first = [0];
        let read = self.stream.read(&mut first);
        // Whoever has asked is answered first.
        let read = if self.unjudged.is_some() {
            tokio::select! {
                biased;
                read = read => read?,
                () = tokio::time::sleep(JUDGE_AGAIN) => return Ok(Next::Quiet),
            }
        } else if let Some((until_ms, quiet)) = self.ends_ms {
            tokio::select! {
                biased;
                read = read => read?,
                () = until(quiet.unwrap_or(until_ms)) => return Ok(Next::End),
            }
        } else {
            read.await?
        };
        Ok(if read == 0 {
            Next::Gone
        } else {
            Next::Call(first[0])
        })
    }

    /// The call that begins with `first`, or its [`HEAD`]. `None` if the client goes before
    /// its end.
    async fn call(&mut self, first: u8, head: bool) -> io::Result<Option<Vec<u8>>> {
        let first = [first];
        let mut call = first.as_slice().chain(&mut self.stream);
        let keep = if head { HEAD } else { usize::MAX };
        match in_time(read_rm_message_async(&mut call, keep)).await {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
            message => message.map(Some),
        }
    }

    /// End it because of `why`, not before the client may connect again. There are so many
    /// at a time that wait for that; further ones hold nothing, so they go at once.
    async fn refuse(mut self, why: &'static str) -> io::Result<()> {
        let waits = self.refused.and_then(|(refused, peer)| {
            refused.say(peer, &why);
            refused.places.take_now(Source::of(peer.ip()))
        });
        if waits.is_some() {
            self.unjudged = None;
            // Until the client goes by itself.
            let mut nowhere = tokio::io::sink();
            let read = tokio::io::copy(&mut self.stream, &mut nowhere);
            let _ = tokio::time::timeout(PAUSE, read).await;
        }
        self.end().await
    }

    /// End it so that the client has all that was sent to it.
    async fn end(mut self) -> io::Result<()> {
        let end = async {
            self.stream.shutdown().await?;
            tokio::io::copy(&mut self.stream, &mut tokio::io::sink()).await
        };
        tokio::time::timeout(DRAIN, end)
            .await
            .map_or(Ok(()), |ended| ended.map(drop))
    }
}

async fn in_time<T>(call: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    let done = tokio::time::timeout(ONE_CALL, call).await;
    done.unwrap_or_else(|_| {
        let why = "a call or its answer took too long";
        Err(io::Error::new(io::ErrorKind::TimedOut, why))
    })
}

enum Next {
    /// A call, with this byte.
    Call(u8),
    /// Nothing, for a while.
    Quiet,
    /// The client went.
    Gone,
    /// It is time, and nothing is asked.
    End,
}

/// The answer to what is no procedure of NFS, or its NULL.
fn known<F: Service>(header: &RpcCallHeader) -> Option<Vec<u8>> {
    const PROG_UNAVAIL: u32 = 1;
    const PROG_MISMATCH: u32 = 2;
    const PROC_UNAVAIL: u32 = 3;
    let status = match (header.program, header.version, header.procedure) {
        // A client asks over the same connection whether it may be called back.
        (crate::nfs4_server::NFS4_CB_PROGRAM, _, 0) => 0,
        (NFS_PROGRAM, version, procedure) => {
            match (F::LOWEST..=4)
                .contains(&version)
                .then_some((version, procedure))
            {
                None => PROG_MISMATCH,
                Some((_, 0)) => 0,
                Some((4, 2..)) => PROC_UNAVAIL,
                Some(_) => return None,
            }
        }
        (crate::nfs3_mount::MOUNT3_PROGRAM, _, _) if F::LOWEST == 3 => return None,
        _ => PROG_UNAVAIL,
    };
    let mut w = XdrWriter::new();
    encode_reply_accepted(&mut w, header.xid, status);
    if status == PROG_MISMATCH {
        w.write_u32(F::LOWEST);
        w.write_u32(4);
    }
    Some(w.into_bytes())
}

fn now_ms() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(u64::MAX, |d| {
        u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
    })
}

async fn until(at_ms: u64) {
    tokio::time::sleep(Duration::from_millis(at_ms.saturating_sub(now_ms()))).await;
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use kiseki_common::rights::Identity;
    use tokio::io::DuplexStream;

    use super::*;
    use crate::nfs_pass::GivenPass;

    const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));

    /// Answers with as many bytes as this.
    struct Files(usize);

    impl Service for Files {
        const LOWEST: u32 = 3;

        fn tenant(&self) -> OrgId {
            TENANT
        }

        async fn answer(&self, _: &RpcCallHeader, message: &[u8], by: Caller) -> Vec<u8> {
            assert!(by.who.identity().is_some());
            assert_eq!(message.len(), WRITE);
            vec![1; self.0]
        }
    }

    /// What is said of a pass, one after the other; the last one again and again.
    struct Says(Mutex<Vec<Result<(), NoPass>>>);

    impl Says {
        fn of(says: &[Result<(), NoPass>]) -> Self {
            Self(Mutex::new(says.iter().rev().copied().collect()))
        }
    }

    #[async_trait::async_trait]
    impl Passes for Says {
        async fn judge(&self, _: OrgId, _: &ShownPass) -> Result<(Requester, u64), NoPass> {
            let mut says = self.0.lock().unwrap();
            let now = if says.len() > 1 {
                says.pop()
            } else {
                says.last().copied()
            };
            now.unwrap()?;
            let identity = Identity {
                issuer: "https://login.example".into(),
                subject: "alice".into(),
                groups: Vec::new().into(),
            };
            Ok((Requester::identified(TENANT, identity), u64::MAX / 1000))
        }

        async fn give(
            &self,
            _: OrgId,
            _: &str,
            _: [u8; 32],
            _: Option<u64>,
        ) -> Result<GivenPass, crate::mem_gateway::rights::NotGiven> {
            unreachable!()
        }
    }

    /// A client's end, and the connection of whom `passes` judges.
    async fn connected(passes: &Says) -> (DuplexStream, Connection<'_, DuplexStream>) {
        let (client, server) = tokio::io::duplex(1 << 16);
        let shown = Shown::Pass(ShownPass {
            pass: String::new(),
            key: [0; 32],
        });
        let mut connection = Connection::new(server, shown, passes);
        let place = Arc::new(tokio::sync::Semaphore::new(1)).acquire_owned();
        connection.unjudged = Some(place.await.unwrap());
        (client, connection)
    }

    /// The length of [`write`]'s call.
    const WRITE: usize = 200_000;

    /// A long call of `NFSv3`.
    async fn write(client: &mut DuplexStream) -> io::Result<()> {
        let mut call = XdrWriter::new();
        for word in [9, 0, 2, NFS_PROGRAM, 3, 7, 0, 0, 0, 0] {
            call.write_u32(word);
        }
        let mut call = call.into_bytes();
        call.resize(WRITE, 0);
        write_rm_message_async(client, &call).await
    }

    const YES: Result<(), NoPass> = Ok(());
    const LATER: Result<(), NoPass> = Err(NoPass::Unavailable);
    const OVER: Result<(), NoPass> = Err(NoPass::Over);

    #[tokio::test(start_paused = true)]
    async fn a_call_that_does_not_arrive_is_not_waited_for() {
        let passes = Says::of(&[YES]);
        let (mut client, connection) = connected(&passes).await;
        // It is said to be long, and there is nothing of it.
        client.write_all(&[0x80, 0xFF, 0xFF, 0xF0]).await.unwrap();
        let begin = tokio::time::Instant::now();
        let ended = tokio::time::timeout(ONE_CALL * 2, connection.serve(&Files(8))).await;
        assert_eq!(ended.unwrap().unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(begin.elapsed().as_secs(), ONE_CALL.as_secs());
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_takes_no_answer_is_not_waited_for() {
        let passes = Says::of(&[YES]);
        let (mut client, connection) = connected(&passes).await;
        let serve = tokio::time::timeout(ONE_CALL * 2, connection.serve(&Files(1 << 20)));
        let (sent, ended) = tokio::join!(write(&mut client), serve);
        sent.unwrap();
        assert_eq!(ended.unwrap().unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    /// What it asks before it can be judged is not done, though its pass counts by the time
    /// that the call is there.
    #[tokio::test(start_paused = true)]
    async fn an_unjudged_client_is_told_later_and_then_served() {
        // At the start, with the first call's first byte, and from the second on.
        let passes = Says::of(&[LATER, LATER, YES]);
        let (mut client, connection) = connected(&passes).await;
        let asks = async {
            write(&mut client).await.unwrap();
            let later = read_rm_message_async(&mut client, usize::MAX).await;
            write(&mut client).await.unwrap();
            let done = read_rm_message_async(&mut client, usize::MAX).await;
            drop(client);
            (later.unwrap(), done.unwrap())
        };
        let ((later, done), ended) = tokio::join!(asks, connection.serve(&Files(8)));
        ended.unwrap();
        assert_eq!(later[24..28], 10_008_u32.to_be_bytes());
        assert_eq!(done, [1; 8]);
    }

    /// Linux would come again at once, with the same one.
    #[tokio::test(start_paused = true)]
    async fn who_comes_with_an_old_certificate_waits() {
        let passes = Says::of(&[]);
        let (_client, mut connection) = connected(&passes).await;
        let refused = Refused {
            places: Places::new(1),
            said: Mutex::default(),
        };
        connection.shown = Shown::Certificate {
            until_ms: 1,
            key: None,
            bound: Arc::default(),
        };
        connection.refused = Some((&refused, SocketAddr::from(([10, 0, 0, 1], 1))));
        let begin = tokio::time::Instant::now();
        let serve = connection.serve(&Files(8));
        let ended = tokio::time::timeout(PAUSE * 9, serve).await;
        ended.unwrap().unwrap();
        assert!(begin.elapsed() >= PAUSE, "{:?}", begin.elapsed());
    }

    /// A call that was there when the certificate ended, also one that everybody may make.
    #[tokio::test(start_paused = true)]
    async fn nothing_is_answered_after_the_end() {
        for (until_ms, answers) in [(u64::MAX, true), (1, false)] {
            let passes = Says::of(&[YES]);
            let (mut client, mut connection) = connected(&passes).await;
            connection.ends_ms = Some((until_ms, None));
            let mut null = XdrWriter::new();
            for word in [9, 0, 2, NFS_PROGRAM, 3, 0, 0, 0, 0, 0] {
                null.write_u32(word);
            }
            // It is there before the connection is looked at.
            let null = null.into_bytes();
            write_rm_message_async(&mut client, &null).await.unwrap();
            let second = std::time::Duration::from_secs(1);
            let _ = tokio::time::timeout(second, connection.serve(&Files(8))).await;
            let answer = read_rm_message_async(&mut client, usize::MAX).await;
            assert_eq!(answer.is_ok(), answers);
        }
    }

    /// Nobody asks anything on it, and it holds a place.
    #[tokio::test(start_paused = true)]
    async fn an_unjudged_client_is_judged_again_by_itself() {
        let passes = Says::of(&[LATER, LATER, OVER]);
        let (_client, connection) = connected(&passes).await;
        let begin = tokio::time::Instant::now();
        let serve = connection.serve(&Files(8));
        let ended = tokio::time::timeout(JUDGE_AGAIN * 9, serve).await;
        ended.unwrap().unwrap();
        let took = begin.elapsed();
        assert!(
            took >= JUDGE_AGAIN * 2 && took < JUDGE_AGAIN * 3,
            "{took:?}"
        );
    }

    #[tokio::test]
    async fn no_more_than_the_head_of_an_unjudged_call_is_kept() {
        let passes = Says::of(&[LATER]);
        let (mut client, mut connection) = connected(&passes).await;
        let read = async {
            assert_eq!(connection.stream.read_u8().await.unwrap(), 0x80);
            connection.call(0x80, true).await.unwrap().unwrap()
        };
        let (sent, call) = tokio::join!(write(&mut client), read);
        sent.unwrap();
        assert_eq!(call.len(), HEAD);
    }

    #[tokio::test]
    async fn the_head_of_a_long_call_is_kept_and_the_next_one_is_found() {
        let (mut client, mut server) = tokio::io::duplex(1 << 20);
        // Two fragments, and another call.
        for part in [&[0, 0, 0, 5][..], b"hello", &[0x80, 0, 0, 6], b" there"] {
            client.write_all(part).await.unwrap();
        }
        write_rm_message_async(&mut client, b"next").await.unwrap();
        assert_eq!(
            read_rm_message_async(&mut server, 7).await.unwrap(),
            b"hello t"
        );
        assert_eq!(
            read_rm_message_async(&mut server, 7).await.unwrap(),
            b"next"
        );
        client.write_all(&[0x80, 0, 0, 9, 1]).await.unwrap();
        drop(client);
        let cut = read_rm_message_async(&mut server, 7).await.unwrap_err();
        assert_eq!(cut.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn a_log_does_not_say_it_for_each_client() {
        let refused = Refused {
            places: Places::new(1),
            said: Mutex::default(),
        };
        let peer = SocketAddr::from(([10, 0, 0, 1], 1));
        for _ in 0..5 {
            refused.say(peer, &"why");
        }
        assert_eq!(refused.said.lock().unwrap().1, 4);
    }
}
