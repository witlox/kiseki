//! TLS configuration for mTLS with Cluster CA validation.
//!
//! Spec: I-Auth1, I-K13.

use std::io::BufReader;
use std::sync::Arc;

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::TlsConnector;

use crate::error::TransportError;

/// The parser's own words are left out: they quote the line it stumbled over,
/// and in a file without line breaks that is the whole key.
fn unreadable(what: &str) -> TransportError {
    TransportError::ConfigError(format!("the {what} is not valid PEM"))
}

/// TLS configuration for a Kiseki node (client or server role).
///
/// Holds the Cluster CA trust root, the node's own certificate chain,
/// and private key. Both client and server sides require mTLS — the
/// server demands a client cert, and the client validates the server
/// against the Cluster CA.
#[derive(Clone)]
pub struct TlsConfig {
    /// TLS connector for outbound connections.
    connector: TlsConnector,
    /// Cluster CA root certificates (for verification).
    ca_certs: Vec<CertificateDer<'static>>,
}

/// What a server checks of a client certificate beyond the cluster CA.
#[derive(Debug, Clone, Copy)]
enum ClientCheck {
    None,
    Role(&'static str),
    BootstrapTenant(kiseki_common::ids::OrgId),
    /// None is asked for; one that is there names at most one tenant.
    AnyTenantIfPresent,
}

impl TlsConfig {
    /// Build a TLS configuration from PEM-encoded materials.
    ///
    /// - `ca_pem`: Cluster CA certificate(s) in PEM format.
    /// - `cert_pem`: This node's certificate chain in PEM format.
    /// - `key_pem`: This node's private key in PEM format.
    pub fn from_pem(
        ca_pem: &[u8],
        cert_pem: &[u8],
        key_pem: &[u8],
    ) -> Result<Self, TransportError> {
        let (client_config, ca_certs) = Self::client_config(ca_pem, cert_pem, key_pem)?;

        Ok(Self {
            connector: TlsConnector::from(Arc::new(client_config)),
            ca_certs,
        })
    }

    /// Build the client-side `rustls::ClientConfig` used for outbound
    /// mTLS, plus the parsed Cluster CA chain.
    ///
    /// `from_pem` wraps this in a [`TlsConnector`]; it is exposed
    /// separately so handshake-property tests (negotiated key-exchange
    /// group, protocol version) can assert against the *production*
    /// configuration rather than reconstructing an equivalent one.
    ///
    /// - `ca_pem`: Cluster CA certificate(s) in PEM format.
    /// - `cert_pem`: This node's certificate chain in PEM format.
    /// - `key_pem`: This node's private key in PEM format.
    pub fn client_config(
        ca_pem: &[u8],
        cert_pem: &[u8],
        key_pem: &[u8],
    ) -> Result<(rustls::ClientConfig, Vec<CertificateDer<'static>>), TransportError> {
        // Parse CA certs.
        let ca_certs: Vec<CertificateDer<'static>> =
            rustls_pemfile::certs(&mut BufReader::new(ca_pem))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| unreadable("CA"))?;

        if ca_certs.is_empty() {
            return Err(TransportError::ConfigError(
                "no CA certificates found".into(),
            ));
        }

        // Build root cert store from Cluster CA.
        let mut root_store = rustls::RootCertStore::empty();
        for cert in &ca_certs {
            root_store
                .add(cert.clone())
                .map_err(|e| TransportError::ConfigError(format!("CA add: {e}")))?;
        }

        // Parse node cert chain.
        let node_certs: Vec<CertificateDer<'static>> =
            rustls_pemfile::certs(&mut BufReader::new(cert_pem))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| unreadable("cert"))?;

        if node_certs.is_empty() {
            return Err(TransportError::ConfigError(
                "no node certificates found".into(),
            ));
        }

        // Parse private key.
        let key = rustls_pemfile::private_key(&mut BufReader::new(key_pem))
            .map_err(|_| unreadable("key"))?
            .ok_or_else(|| TransportError::ConfigError("no private key found".into()))?;

        // Build client config with mTLS.
        let client_config = rustls::ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_client_auth_cert(node_certs, key)
            .map_err(|e| TransportError::ConfigError(format!("client config: {e}")))?;

        Ok((client_config, ca_certs))
    }

    /// Build a server TLS configuration that requires client certificates.
    ///
    /// Optionally accepts CRL PEM data for certificate revocation checking.
    /// If `crl_pem` is `Some`, revoked client certificates will be rejected
    /// at TLS handshake time.
    ///
    /// Returns a `rustls::ServerConfig` for use in listeners.
    pub fn server_config(
        ca_pem: &[u8],
        cert_pem: &[u8],
        key_pem: &[u8],
    ) -> Result<rustls::ServerConfig, TransportError> {
        Self::server_config_with_crl(ca_pem, cert_pem, key_pem, None)
    }

    /// Build a server TLS configuration with optional CRL checking.
    #[tracing::instrument(skip(ca_pem, cert_pem, key_pem, crl_pem), fields(ca_pem_len = ca_pem.len(), cert_pem_len = cert_pem.len(), has_crl = crl_pem.is_some()))]
    pub fn server_config_with_crl(
        ca_pem: &[u8],
        cert_pem: &[u8],
        key_pem: &[u8],
        crl_pem: Option<&[u8]>,
    ) -> Result<rustls::ServerConfig, TransportError> {
        Self::server_config_for(ca_pem, cert_pem, key_pem, crl_pem, ClientCheck::None)
    }

    /// As [`Self::server_config_with_crl`], and the client certificate
    /// must also carry `role` (`spiffe://cluster/<role>/<id>`, see
    /// [`crate::roles`]). A certificate of another role fails the
    /// handshake (GH #109: only keyservers may speak the key group's Raft).
    pub fn server_config_requiring_client_role(
        ca_pem: &[u8],
        cert_pem: &[u8],
        key_pem: &[u8],
        crl_pem: Option<&[u8]>,
        role: &'static str,
    ) -> Result<rustls::ServerConfig, TransportError> {
        Self::server_config_for(ca_pem, cert_pem, key_pem, crl_pem, ClientCheck::Role(role))
    }

    /// For the NFS listeners, which serve the `bootstrap` tenant only: a client
    /// certificate is verified as in [`Self::server_config_with_crl`], and one that
    /// names any other tenant fails the handshake (I-T1; see
    /// [`crate::roles::single_tenant_surface_admits`]). One with a pass needs nobody's
    /// signature ([`crate::nfs_pass`]): the listener judges the pass.
    pub fn server_config_for_nfs(
        ca_pem: &[u8],
        cert_pem: &[u8],
        key_pem: &[u8],
        crl_pem: Option<&[u8]>,
        bootstrap: kiseki_common::ids::OrgId,
    ) -> Result<rustls::ServerConfig, TransportError> {
        Self::server_config_for(
            ca_pem,
            cert_pem,
            key_pem,
            crl_pem,
            ClientCheck::BootstrapTenant(bootstrap),
        )
    }

    /// ADR-058 D3, for S3, where a request can have a signature instead: a
    /// client may come without a certificate. One that it presents is
    /// verified as in [`Self::server_config_with_crl`], and has to meet
    /// [`crate::roles::every_tenant_surface_admits`].
    pub fn server_config_with_optional_tenant(
        ca_pem: &[u8],
        cert_pem: &[u8],
        key_pem: &[u8],
        crl_pem: Option<&[u8]>,
    ) -> Result<rustls::ServerConfig, TransportError> {
        Self::server_config_for(
            ca_pem,
            cert_pem,
            key_pem,
            crl_pem,
            ClientCheck::AnyTenantIfPresent,
        )
    }

    /// As [`Self::client_config`], and the server certificate must also
    /// carry `role`, so this client never talks to a peer of another
    /// role that answers at the address it dialled (GH #109: a key
    /// group leader replicates master keys only to keyservers).
    pub fn client_config_requiring_server_role(
        ca_pem: &[u8],
        cert_pem: &[u8],
        key_pem: &[u8],
        role: &'static str,
    ) -> Result<rustls::ClientConfig, TransportError> {
        let (mut config, ca_certs) = Self::client_config(ca_pem, cert_pem, key_pem)?;
        let mut roots = rustls::RootCertStore::empty();
        for cert in ca_certs {
            roots
                .add(cert)
                .map_err(|e| TransportError::ConfigError(format!("CA add: {e}")))?;
        }
        let inner = rustls::client::WebPkiServerVerifier::builder(Arc::new(roots))
            .build()
            .map_err(|e| TransportError::ConfigError(format!("server verifier: {e}")))?;
        config
            .dangerous()
            .set_certificate_verifier(Arc::new(crate::roles::RoleServerVerifier::new(inner, role)));
        Ok(config)
    }

    /// How a listener without TLS checks a client's certificate (ADR-056 L4): by the same CA and
    /// revocation list, and the same rules, as a TLS listener of [`Self::server_config_with_crl`].
    ///
    /// # Errors
    /// The CA or the list cannot be used.
    pub fn client_cert_verifier(
        ca_pem: &[u8],
        crl_pem: Option<&[u8]>,
    ) -> Result<Arc<dyn rustls::server::danger::ClientCertVerifier>, TransportError> {
        Self::verifier_for(ca_pem, crl_pem, ClientCheck::None)
    }

    fn server_config_for(
        ca_pem: &[u8],
        cert_pem: &[u8],
        key_pem: &[u8],
        crl_pem: Option<&[u8]>,
        check: ClientCheck,
    ) -> Result<rustls::ServerConfig, TransportError> {
        let client_verifier = Self::verifier_for(ca_pem, crl_pem, check)?;

        // Parse server cert chain and key.
        let server_certs: Vec<CertificateDer<'static>> =
            rustls_pemfile::certs(&mut BufReader::new(cert_pem))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| unreadable("cert"))?;

        let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut BufReader::new(key_pem))
            .map_err(|_| unreadable("key"))?
            .ok_or_else(|| TransportError::ConfigError("no private key found".into()))?;

        // ADR-038 §D4.1 / RFC 8446 §B.4 — restrict to TLS 1.3 only.
        // The mainline NFS-over-TLS path targets kernel 6.5+ which
        // negotiates TLS 1.3 exclusively; allowing TLS 1.2 would
        // expose us to the legacy cipher-suite surface (CBC-mode
        // suites etc.) for no compatibility benefit.
        //
        // Belt and suspenders: filter the CryptoProvider's
        // `cipher_suites` to TLS 1.3 only AND pass `&[TLS13]` to
        // `with_protocol_versions`. The provider filter is the
        // load-bearing one (it removes the suites entirely so a
        // misconfigured peer can't even propose them); the version
        // filter pins the ClientHello supported_versions extension.
        let mut provider = rustls::crypto::aws_lc_rs::default_provider();
        provider
            .cipher_suites
            .retain(|cs| cs.version() == &rustls::version::TLS13);
        rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| TransportError::ConfigError(format!("tls 1.3-only: {e}")))?
            .with_client_cert_verifier(client_verifier)
            .with_single_cert(server_certs, key)
            .map_err(|e| TransportError::ConfigError(format!("server config: {e}")))
    }

    fn verifier_for(
        ca_pem: &[u8],
        crl_pem: Option<&[u8]>,
        check: ClientCheck,
    ) -> Result<Arc<dyn rustls::server::danger::ClientCertVerifier>, TransportError> {
        use rustls::pki_types::CertificateRevocationListDer;

        // Parse CA for client cert verification.
        let ca_certs: Vec<CertificateDer<'static>> =
            rustls_pemfile::certs(&mut BufReader::new(ca_pem))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| unreadable("CA"))?;

        let mut root_store = rustls::RootCertStore::empty();
        for cert in &ca_certs {
            root_store.add(cert.clone()).map_err(|e| {
                tracing::warn!(error = %e, "TlsConfig: failed to add CA cert to root store");
                TransportError::ConfigError(format!("CA add: {e}"))
            })?;
        }

        let mut verifier_builder =
            rustls::server::WebPkiClientVerifier::builder(Arc::new(root_store));

        // Add CRLs if provided.
        if let Some(crl_data) = crl_pem {
            let crls: Vec<CertificateRevocationListDer<'static>> =
                rustls_pemfile::crls(&mut BufReader::new(crl_data))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| unreadable("CRL"))?;
            if !crls.is_empty() {
                verifier_builder = verifier_builder.with_crls(crls);
            }
        }

        if matches!(check, ClientCheck::AnyTenantIfPresent) {
            verifier_builder = verifier_builder.allow_unauthenticated();
        }

        let client_verifier = verifier_builder
            .build()
            .map_err(|e| TransportError::ConfigError(format!("client verifier: {e}")))?;
        Ok(match check {
            ClientCheck::Role(role) => {
                Arc::new(crate::roles::RoleClientVerifier::new(client_verifier, role))
            }
            ClientCheck::BootstrapTenant(t) => {
                let others = crate::roles::TenantClientVerifier::new(client_verifier, t);
                Arc::new(crate::nfs_pass::NfsClientVerifier::new(Arc::new(others)))
            }
            ClientCheck::AnyTenantIfPresent => {
                Arc::new(crate::roles::TenantClientVerifier::every(client_verifier))
            }
            ClientCheck::None => client_verifier,
        })
    }

    /// Get the TLS connector for outbound connections.
    pub(crate) fn connector(&self) -> &TlsConnector {
        &self.connector
    }
}

impl std::fmt::Debug for TlsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsConfig")
            .field("ca_count", &self.ca_certs.len())
            .finish_non_exhaustive()
    }
}

/// Whether all that this program offers over TLS is of the FIPS module, and approved.
#[must_use]
pub fn tls_is_fips() -> bool {
    rustls::crypto::aws_lc_rs::default_provider().fips()
}
