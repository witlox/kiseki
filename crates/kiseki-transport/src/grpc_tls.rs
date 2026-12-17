//! TLS for the tonic gRPC listeners, terminated by rustls (GH #339).
//!
//! tonic's `ServerTlsConfig` takes a CA, a certificate and a key, but no
//! CRL, so the data-path and advisory gRPC listeners, and the keyserver's,
//! could not check revocation. Here the TLS session is accepted by a `tokio_rustls`
//! acceptor built from the same `rustls::ServerConfig` as the other
//! listeners (`kiseki-server`'s `runtime.rs::listener_tls`, or the
//! keyserver's role-checking config, each of which loads the CRL), and the
//! accepted streams are handed to `serve_with_incoming_shutdown`.
//!
//! tonic implements `Connected` for `tokio_rustls::server::TlsStream<TcpStream>`,
//! so handlers still find `TlsConnectInfo<TcpConnectInfo>` and the peer
//! certificates in the request extensions, as they did under tonic's own
//! TLS.

use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::server::TlsStream;
use tokio_stream::wrappers::ReceiverStream;

/// How long a client may take to complete the TLS handshake before the
/// connection is dropped.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The stream of accepted TLS sessions for `serve_with_incoming_shutdown`.
pub type TlsIncoming = ReceiverStream<Result<TlsStream<TcpStream>, std::io::Error>>;

/// Accept TCP connections on `listener` and yield the ones whose TLS
/// handshake succeeds under `config`. ALPN is set to `h2`. Handshakes run
/// on their own tasks, so a slow or hostile client does not hold up the
/// accept loop. A refused handshake (for example a client certificate
/// the CRL revokes) is logged and dropped; it is never yielded, so it
/// never reaches a handler. The loop ends when the server drops the
/// stream.
pub fn incoming(
    listener: TcpListener,
    config: &Arc<rustls::ServerConfig>,
    what: &'static str,
) -> TlsIncoming {
    let mut config = (**config).clone();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                r = listener.accept() => r,
                () = tx.closed() => return,
            };
            let (tcp, peer) = match accepted {
                Ok(x) => x,
                Err(e) => {
                    tracing::warn!(listener = what, error = %e, "gRPC TLS accept failed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            // tonic sets this on its own incoming; a custom one must.
            let _ = tcp.set_nodelay(true);
            let acceptor = acceptor.clone();
            let tx = tx.clone();
            tokio::spawn(async move {
                match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await {
                    Ok(Ok(tls)) => {
                        let _ = tx.send(Ok(tls)).await;
                    }
                    Ok(Err(e)) => {
                        tracing::warn!(listener = what, %peer, error = %e, "gRPC TLS handshake refused");
                    }
                    Err(_) => {
                        tracing::warn!(listener = what, %peer, "gRPC TLS handshake timed out");
                    }
                }
            });
        }
    });
    ReceiverStream::new(rx)
}
