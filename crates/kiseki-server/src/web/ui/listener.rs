//! The listener of the web page on a cluster with TLS. Signing in is showing a certificate: there
//! is no password, no cookie and no token.

use std::fmt::Display;
use std::future::Future as _;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::extract::Request;
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Router;
use kiseki_advisory::stream::Handshakes;
use kiseki_common::locks::LockOrWarn as _;
use kiseki_transport::roles::{admin_role, valid_until_ms, AdminRole};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::time::Sleep;

/// How long a browser may take for the handshake, or to say what it wants.
const WAIT: Duration = Duration::from_secs(10);

/// How long a browser may take to read an answer.
const READ_WITHIN: Duration = Duration::from_secs(30);

/// Connections of admins and SREs at a time. A browser opens up to six.
pub(super) const CONNECTIONS: usize = 256;

/// A line in the log about connections that were turned away comes no more often.
const TOLD_EVERY: Duration = Duration::from_secs(60);

/// The certificate of a connection, as the handshake has verified it. Nothing that a client sends
/// in a request can say it.
#[derive(Clone)]
pub(super) struct Shown(pub(super) Arc<[u8]>);

/// Who looks at the page.
#[derive(Clone)]
pub(crate) enum Caller {
    /// An admin or an SRE, by the certificate.
    Certificate { leaf: Arc<[u8]>, role: AdminRole },
    /// A cluster without TLS has no certificates. As everywhere on such a one, whoever gets this
    /// far is a cluster admin.
    WithoutTls,
}

impl Caller {
    pub(crate) fn role(&self) -> AdminRole {
        match self {
            Self::Certificate { role, .. } => *role,
            Self::WithoutTls => AdminRole::ClusterAdmin,
        }
    }
}

/// Lets in a cluster admin and the two SRE roles, and nobody else.
pub(super) async fn by_certificate(mut request: Request, next: Next) -> Response {
    let shown = request.extensions().get::<Shown>().cloned();
    let caller = shown.and_then(|shown| {
        // A connection can outlive the certificate that it was opened with.
        let until = valid_until_ms(&shown.0)?;
        let (role, _) = admin_role(&shown.0)?;
        (until > crate::operation_records::running::now_ms()).then_some(Caller::Certificate {
            leaf: shown.0,
            role,
        })
    });
    let Some(caller) = caller else {
        let why = "This page is for cluster admins and SREs: it takes a certificate with \
                   OU=admin, OU=sre-on-call or OU=sre-incident-response.\n";
        let close = [(header::CONNECTION, "close")];
        return (StatusCode::FORBIDDEN, close, why).into_response();
    };
    request.extensions_mut().insert(caller);
    next.run(request).await
}

/// How many connections were turned away since the log has said so, and when that was.
#[derive(Default)]
struct TurnedAway(Mutex<(u64, Option<Instant>)>);

impl TurnedAway {
    /// Whoever reaches the port can do this as often as they like, so the log does not have each.
    fn one(&self, from: SocketAddr, why: impl Display) {
        tracing::debug!(%from, %why, "web page: a connection was turned away");
        if let Some(number) = self.to_tell(Instant::now()) {
            tracing::warn!(
                number,
                "web page: connections were turned away. This comes once a minute at most, with \
                 their number since the last time; `debug` has each"
            );
        }
    }

    fn to_tell(&self, now: Instant) -> Option<u64> {
        let mut all = self.0.lock().lock_or_warn("web_page.turned_away");
        all.0 += 1;
        if all.1.is_some_and(|told| now < told + TOLD_EVERY) {
            return None;
        }
        all.1 = Some(now);
        Some(std::mem::take(&mut all.0))
    }
}

/// A connection that ends if the other side does not read what it is sent.
struct Patient<S> {
    stream: S,
    /// Runs from when something did not go out at once until all has gone out.
    until: Option<Pin<Box<Sleep>>>,
}

impl<S> Patient<S> {
    fn new(stream: S) -> Self {
        let until = None;
        Self { stream, until }
    }

    fn in_time<T>(
        &mut self,
        cx: &mut Context<'_>,
        went: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if went.is_pending() && self.until.is_none() {
            self.until = Some(Box::pin(tokio::time::sleep(READ_WITHIN)));
        }
        let until = self.until.as_mut();
        if until.is_some_and(|until| until.as_mut().poll(cx).is_ready()) {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        went
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Patient<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        into: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, into)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Patient<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        some: &[u8],
    ) -> Poll<io::Result<usize>> {
        let went = Pin::new(&mut self.stream).poll_write(cx, some);
        self.in_time(cx, went)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let went = Pin::new(&mut self.stream).poll_flush(cx);
        if went.is_ready() {
            self.until = None;
        }
        self.in_time(cx, went)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let went = Pin::new(&mut self.stream).poll_shutdown(cx);
        self.in_time(cx, went)
    }
}

async fn answer<S>(stream: S, page: Router) -> hyper::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = hyper_util::service::TowerToHyperService::new(page.into_service());
    let mut http = hyper::server::conn::http1::Builder::new();
    http.timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(WAIT);
    let io = hyper_util::rt::TokioIo::new(stream);
    http.serve_connection(io, service).await
}

/// Serves `page` to those whose certificate `tls` accepts, on no more than `connections` at a
/// time. Goes on until the process ends.
pub(crate) async fn serve(
    listener: TcpListener,
    tls: Arc<rustls::ServerConfig>,
    page: Router,
    connections: usize,
) {
    let acceptor = tokio_rustls::TlsAcceptor::from(tls);
    let connections = Arc::new(Semaphore::new(connections));
    let handshakes = Handshakes::default();
    let turned_away = Arc::new(TurnedAway::default());
    loop {
        let (stream, from) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                tracing::warn!(%error, "web page: a connection was not accepted");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let turned_away = Arc::clone(&turned_away);
        let Some(handshake) = handshakes.begin(from.ip()) else {
            turned_away.one(from, "too many handshakes");
            continue;
        };
        let (acceptor, page) = (acceptor.clone(), page.clone());
        let connections = Arc::clone(&connections);
        tokio::spawn(async move {
            let stream = match tokio::time::timeout(WAIT, acceptor.accept(stream)).await {
                Ok(Ok(stream)) => stream,
                Ok(Err(error)) => return turned_away.one(from, error),
                Err(_) => return turned_away.one(from, "the handshake took too long"),
            };
            let chain = stream.get_ref().1.peer_certificates();
            let Some(leaf) = chain.and_then(|chain| chain.first()) else {
                return;
            };
            // Who is only told that this is not for them has no more than the place of their
            // handshake, and takes none from an admin.
            let _place = if admin_role(leaf).is_some() {
                drop(handshake);
                let Ok(connection) = connections.try_acquire_owned() else {
                    return turned_away.one(from, "too many connections");
                };
                (None, Some(connection))
            } else {
                (Some(handshake), None)
            };
            let page = page.layer(axum::Extension(Shown(leaf.as_ref().into())));
            if let Err(error) = answer(Patient::new(stream), page).await {
                tracing::debug!(%from, %error, "web page: a connection ended");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[test]
    fn the_log_has_one_line_a_minute_and_their_number() {
        let (all, now) = (TurnedAway::default(), Instant::now());
        let seconds = |n| now + Duration::from_secs(n);
        assert_eq!(all.to_tell(now), Some(1));
        for n in 1..60 {
            assert_eq!(all.to_tell(seconds(n)), None, "{n}");
        }
        assert_eq!(all.to_tell(seconds(60)), Some(60));
        assert_eq!(all.to_tell(seconds(61)), None);
    }

    fn page() -> Router {
        let long = || async { "x".repeat(1 << 20) };
        Router::new().route("/", axum::routing::get(long))
    }

    const ASK: &[u8] = b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";

    /// Time passes by itself here, as soon as nothing else can happen.
    #[tokio::test(start_paused = true)]
    async fn who_does_not_read_the_answer_loses_the_connection() {
        let (mut browser, stream) = tokio::io::duplex(1024);
        browser.write_all(ASK).await.unwrap();
        let ends = tokio::time::timeout(READ_WITHIN * 2, answer(Patient::new(stream), page()));
        assert!(ends.await.expect("it goes on for ever").is_err());
    }

    /// Nor can it be drawn out by reading a little now and then.
    #[tokio::test(start_paused = true)]
    async fn who_reads_slowly_has_no_more_time() {
        let (mut browser, stream) = tokio::io::duplex(1024);
        browser.write_all(ASK).await.unwrap();
        let reads = tokio::spawn(async move {
            let mut some = [0; 512];
            while browser.read(&mut some).await.is_ok_and(|n| n > 0) {
                tokio::time::sleep(WAIT / 10).await;
            }
        });
        let ends = tokio::time::timeout(READ_WITHIN * 2, answer(Patient::new(stream), page()));
        assert!(ends.await.expect("it goes on for ever").is_err());
        reads.await.unwrap();
    }

    #[tokio::test]
    async fn who_reads_gets_all_of_it() {
        let (mut browser, stream) = tokio::io::duplex(1024);
        browser.write_all(ASK).await.unwrap();
        let answered = tokio::spawn(answer(Patient::new(stream), page()));
        let mut said = Vec::new();
        browser.read_to_end(&mut said).await.unwrap();
        assert!(said.len() > 1 << 20, "{}", said.len());
        answered.await.unwrap().unwrap();
    }
}
