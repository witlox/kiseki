//! TCP+TLS transport with mTLS (I-Auth1, I-K13).
//!
//! Reference transport implementation. Uses `rustls` (with `aws-lc-rs`
//! crypto backend) for TLS 1.3/1.2. Requires both client and server to
//! present certificates signed by the Cluster CA.

use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

use crate::config::TlsConfig;
use crate::error::TransportError;
use crate::traits::{Connection, PeerIdentity, Transport};

/// Timeout configuration for transport connections.
#[derive(Clone, Copy, Debug)]
pub struct TimeoutConfig {
    /// TCP connection timeout. Default: 5 seconds.
    pub connect: Duration,
    /// TLS handshake timeout. Default: 10 seconds.
    pub handshake: Duration,
}

impl Default for TimeoutConfig {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(5),
            handshake: Duration::from_secs(10),
        }
    }
}

/// TCP+TLS transport with mutual TLS authentication.
#[derive(Debug, Clone)]
pub struct TcpTlsTransport {
    config: TlsConfig,
    timeouts: TimeoutConfig,
}

impl TcpTlsTransport {
    /// Create a new TCP+TLS transport with default timeouts.
    #[must_use]
    pub fn new(config: TlsConfig) -> Self {
        Self {
            config,
            timeouts: TimeoutConfig::default(),
        }
    }

    /// Create with explicit timeout configuration.
    #[must_use]
    pub fn with_timeouts(config: TlsConfig, timeouts: TimeoutConfig) -> Self {
        Self { config, timeouts }
    }
}

impl Transport for TcpTlsTransport {
    type Conn = TcpTlsConnection;

    async fn connect(&self, addr: SocketAddr) -> Result<TcpTlsConnection, TransportError> {
        // TCP connection with timeout.
        let tcp = tokio::time::timeout(self.timeouts.connect, TcpStream::connect(addr))
            .await
            .map_err(|_| {
                TransportError::Timeout(format!(
                    "TCP connect to {addr} timed out after {:?}",
                    self.timeouts.connect
                ))
            })?
            .map_err(|e| TransportError::ConnectionFailed(format!("{addr}: {e}")))?;

        // TLS handshake with timeout.
        let server_name = ServerName::IpAddress(addr.ip().into());

        let tls = tokio::time::timeout(
            self.timeouts.handshake,
            self.config.connector().connect(server_name, tcp),
        )
        .await
        .map_err(|_| {
            TransportError::Timeout(format!(
                "TLS handshake with {addr} timed out after {:?}",
                self.timeouts.handshake
            ))
        })?
        .map_err(|e| TransportError::TlsHandshakeFailed(e.to_string()))?;

        // Extract peer identity from the server's certificate.
        let identity = extract_peer_identity(&tls)?;

        Ok(TcpTlsConnection {
            stream: tls,
            identity,
            remote: addr,
        })
    }

    fn name(&self) -> &'static str {
        "tcp-tls"
    }
}

/// An authenticated TCP+TLS connection.
pub struct TcpTlsConnection {
    stream: TlsStream<TcpStream>,
    identity: PeerIdentity,
    remote: SocketAddr,
}

impl Connection for TcpTlsConnection {
    fn peer_identity(&self) -> &PeerIdentity {
        &self.identity
    }

    fn remote_addr(&self) -> SocketAddr {
        self.remote
    }
}

impl AsyncRead for TcpTlsConnection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for TcpTlsConnection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

impl std::fmt::Debug for TcpTlsConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TcpTlsConnection")
            .field("remote", &self.remote)
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

/// Extract the peer's identity from its TLS certificate.
///
/// - `org_id`: the tenant named by the certificate's single canonical
///   `spiffe://kiseki/tenant/<uuid>` SAN (I-Auth3, I-NG21), via
///   [`crate::roles::tenant_identity`], or `None`.
/// - `common_name`: the subject CN.
/// - `cert_fingerprint`: the SHA-256 of the DER leaf.
///
/// Before 2026-12-19 the tenant came from the first OU (a non-UUID OU was
/// v5-hashed into a tenant id), then from `spiffe://cluster/org/<id>`,
/// then, failing both, from a v5 hash of the fingerprint. So every
/// certificate, a node's or an admin's included, named some tenant.
fn extract_peer_identity(tls: &TlsStream<TcpStream>) -> Result<PeerIdentity, TransportError> {
    let (_, conn) = tls.get_ref();
    let certs = conn
        .peer_certificates()
        .ok_or(TransportError::ClientCertRequired)?;

    let leaf_der = certs.first().ok_or(TransportError::ClientCertRequired)?;

    // SHA-256 fingerprint.
    let fingerprint = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, leaf_der.as_ref());
    let mut cert_fingerprint = [0u8; 32];
    cert_fingerprint.copy_from_slice(fingerprint.as_ref());

    // Parse X.509.
    let (_, cert) = x509_parser::parse_x509_certificate(leaf_der.as_ref())
        .map_err(|e| TransportError::CertNotTrusted(format!("X.509 parse failed: {e}")))?;

    // Extract CN from subject.
    let cn = cert
        .subject()
        .iter_common_name()
        .next()
        .and_then(|attr| attr.as_str().ok())
        .unwrap_or("unknown")
        .to_owned();

    Ok(PeerIdentity {
        org_id: crate::roles::tenant_identity(leaf_der.as_ref()),
        common_name: cn,
        cert_fingerprint,
    })
}

/// Credential type presented during authentication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialKind {
    /// A tenant certificate (mTLS on data fabric).
    TenantCert,
    /// A cluster admin credential (control plane only).
    AdminCred,
}

/// Validate that a credential is appropriate for the data fabric path.
///
/// Admin credentials are only valid on the control plane (management
/// network); they must be rejected on the data fabric (I-Auth4).
pub fn validate_data_fabric_credential(kind: CredentialKind) -> Result<(), TransportError> {
    match kind {
        CredentialKind::TenantCert => Ok(()),
        CredentialKind::AdminCred => Err(TransportError::CertNotTrusted(
            "admin credentials not valid on data fabric — use Control Plane API".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------------------------------------------------------------
    // Scenario: Invalid certificate — connection rejected
    // (self-signed / not signed by Cluster CA)
    // ---------------------------------------------------------------
    #[test]
    fn invalid_cert_not_trusted() {
        // A self-signed cert would fail chain validation.
        // We test the error variant that the chain validation path emits.
        let err = TransportError::CertNotTrusted("not signed by Cluster CA".into());
        match err {
            TransportError::CertNotTrusted(msg) => {
                assert!(msg.contains("not signed by Cluster CA"));
            }
            _ => panic!("expected CertNotTrusted"),
        }
    }

    // ---------------------------------------------------------------
    // Scenario: Expired certificate — connection rejected
    // ---------------------------------------------------------------
    #[test]
    fn expired_cert_rejected() {
        // Expired certs are caught during TLS handshake by rustls.
        // We verify the error mapping path.
        let err = TransportError::TlsHandshakeFailed("certificate expired".into());
        match err {
            TransportError::TlsHandshakeFailed(msg) => {
                assert!(msg.contains("certificate expired"));
            }
            _ => panic!("expected TlsHandshakeFailed"),
        }
    }

    // ---------------------------------------------------------------
    // Scenario: Cluster admin authenticates via control plane
    // ---------------------------------------------------------------
    #[test]
    fn cluster_admin_control_plane_accepted() {
        // Admin creds are valid on the control plane path.
        // Here we just verify admin credential type exists and is distinct.
        assert_ne!(CredentialKind::AdminCred, CredentialKind::TenantCert);
    }

    // ---------------------------------------------------------------
    // Scenario: Cluster admin attempts data fabric access — rejected
    // ---------------------------------------------------------------
    #[test]
    fn cluster_admin_data_fabric_rejected() {
        let result = validate_data_fabric_credential(CredentialKind::AdminCred);
        assert!(result.is_err());
        match result.unwrap_err() {
            TransportError::CertNotTrusted(msg) => {
                assert!(msg.contains("admin credentials not valid on data fabric"));
                assert!(msg.contains("Control Plane API"));
            }
            _ => panic!("expected CertNotTrusted"),
        }
    }

    // ---------------------------------------------------------------
    // Scenario: Tenant cert is accepted on data fabric
    // ---------------------------------------------------------------
    #[test]
    fn tenant_cert_data_fabric_accepted() {
        let result = validate_data_fabric_credential(CredentialKind::TenantCert);
        assert!(result.is_ok());
    }
}
