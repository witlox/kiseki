//! The certificates with which a client connects to a cluster that has TLS
//! (ADR-042 §2.2, I-Auth1). The same three files, under the same names, as a
//! storage node's.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kiseki_common::ids::OrgId;
use kiseki_gateway::native::canonical_san::CanonicalSanUri;
use kiseki_gateway::native::san_interceptor::extract_canonical_tenant_san;
use kiseki_transport::config::TlsConfig;
use kiseki_transport::roles::ROLE_FABRIC;
use zeroize::Zeroizing;

use crate::sealed_link::Proof;

/// Where the cluster's CA, the tenant's certificate and its key are.
///
/// They are read again for each connection, so a mount goes on if the
/// certificate is replaced by a new one of the same tenant before it expires.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsFiles {
    ca: PathBuf,
    cert: PathBuf,
    key: PathBuf,
}

impl TlsFiles {
    /// `None` if none is given.
    ///
    /// # Errors
    /// Only some are given. Nobody means a connection without TLS by that.
    pub fn of(
        ca: Option<PathBuf>,
        cert: Option<PathBuf>,
        key: Option<PathBuf>,
    ) -> Result<Option<Self>, String> {
        match (ca, cert, key) {
            (None, None, None) => Ok(None),
            (Some(ca), Some(cert), Some(key)) => Ok(Some(Self { ca, cert, key })),
            (ca, cert, key) => {
                let given = [("CA", ca), ("certificate", cert), ("key", key)];
                let missing = given.iter().filter(|(_, file)| file.is_none());
                let missing: Vec<_> = missing.map(|(what, _)| *what).collect();
                Err(format!(
                    "TLS needs a CA, a certificate and a key; missing: {}",
                    missing.join(", ")
                ))
            }
        }
    }

    /// The tenant that the certificate names. The cluster serves this client
    /// as that one and no other.
    ///
    /// # Errors
    /// The certificate cannot be read within ten seconds, or names no tenant,
    /// or several.
    pub fn tenant(&self) -> std::io::Result<OrgId> {
        self.tenant_within(READ_LIMIT)
    }

    fn tenant_within(&self, limit: Duration) -> std::io::Result<OrgId> {
        let (done, waits) = std::sync::mpsc::channel();
        let files = self.clone();
        std::thread::spawn(move || {
            let tenant = read(&files.cert).and_then(|pem| files.tenant_in(&pem));
            let _ = done.send(tenant);
        });
        waits
            .recv_timeout(limit)
            .unwrap_or_else(|_| Err(no_answer()))
    }

    fn tenant_in(&self, pem: &[u8]) -> std::io::Result<OrgId> {
        self.named_in(pem).map(|(_, tenant)| tenant)
    }

    /// What the certificate calls the tenant, and which one that is.
    fn named_in(&self, pem: &[u8]) -> std::io::Result<(CanonicalSanUri, OrgId)> {
        // What is wrong with it is not said in the parser's words: they quote
        // the file, and somebody may have given the key's.
        let leaf = rustls_pemfile::certs(&mut &*pem).next();
        let Some(Ok(leaf)) = leaf else {
            return Err(self.useless("there is no certificate in it"));
        };
        let san = extract_canonical_tenant_san(&leaf).map_err(|e| self.useless(e))?;
        let tenant = uuid::Uuid::parse_str(san.tenant_id()).map_err(|e| self.useless(e))?;
        Ok((san, OrgId(tenant)))
    }

    /// What proves at a sealed link that this client is `tenant`'s (ADR-056 L4).
    fn proof(&self, tenant: OrgId) -> std::io::Result<Proof> {
        let (cert, key) = (read(&self.cert)?, Zeroizing::new(read(&self.key)?));
        let (name, of) = self.named_in(&cert)?;
        if of != tenant {
            return Err(self.useless("it is of another tenant than before"));
        }
        let mut pem = &*cert;
        let chain = rustls_pemfile::certs(&mut pem).map(|der| der.map(|der| der.to_vec()));
        let chain = chain.collect::<Result<Vec<Vec<u8>>, _>>();
        let chain = chain.map_err(|_| self.useless("there is no certificate in it"))?;
        let wrong = |why: &str| std::io::Error::other(format!("{}: {why}", self.key.display()));
        let key = rustls_pemfile::private_key(&mut &**key).ok().flatten();
        let key = key.ok_or_else(|| wrong("there is no key in it"))?;
        let key = rustls::crypto::aws_lc_rs::sign::any_supported_type(&key);
        let key = key.map_err(|_| wrong("there is no key in it that can be used"))?;
        let signed = chain.iter().map(|der| der.clone().into());
        let both = rustls::sign::CertifiedKey::new(signed.collect(), key);
        // One file may be replaced, and the other not yet.
        if both.keys_match().is_err() {
            return Err(wrong("it is not the key of the certificate"));
        }
        Proof::of(chain, name.as_str().to_owned(), &*both.key)
            .ok_or_else(|| wrong("a sealed link needs a certificate with an ECDSA key on P-256"))
    }

    fn useless(&self, why: impl std::fmt::Display) -> std::io::Error {
        std::io::Error::other(format!("{}: {why}", self.cert.display()))
    }

    /// Trusts a server only if its certificate is a storage node's. The
    /// cluster's CA signs the tenants' as well, and one of them must not be
    /// able to pose as a node.
    ///
    /// # Errors
    /// A file cannot be used, or the certificate is not `tenant`'s any more.
    /// The mount has that one's files.
    fn config(&self, tenant: OrgId) -> std::io::Result<Credential> {
        let (ca, cert, key) = (read(&self.ca)?, read(&self.cert)?, read(&self.key)?);
        if self.tenant_in(&cert)? != tenant {
            return Err(self.useless("it is of another tenant than the mount"));
        }
        // rustls does not choose if a build has two, as with `remote-http`.
        // One that the program has chosen stays.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let config = TlsConfig::client_config_requiring_server_role(&ca, &cert, &key, ROLE_FABRIC)
            .map_err(std::io::Error::other)?;
        Ok(Credential {
            config: Arc::new(config),
            renew_at: renew_at(self.valid_until(&cert)?, SystemTime::now()),
        })
    }

    fn valid_until(&self, pem: &[u8]) -> std::io::Result<SystemTime> {
        let leaf = rustls_pemfile::certs(&mut &*pem)
            .next()
            .and_then(Result::ok);
        let until = leaf.and_then(|leaf| kiseki_transport::roles::valid_until_ms(&leaf));
        let until = until.and_then(|ms| UNIX_EPOCH.checked_add(Duration::from_millis(ms)));
        until.ok_or_else(|| self.useless("it does not say until when it is valid"))
    }
}

/// What one connection is opened with.
pub(crate) struct Credential {
    pub(crate) config: Arc<rustls::ClientConfig>,
    /// From then on requests go over a new connection.
    pub(crate) renew_at: SystemTime,
}

/// The servers take no request with a certificate that has expired, on an open
/// connection either (I-Acc1).
const RENEW_BEFORE: Duration = Duration::from_secs(30);

/// If it is not replaced in time, the certificate is used until it expires, and not
/// for one connection after the other.
fn renew_at(until: SystemTime, now: SystemTime) -> SystemTime {
    let early = until.checked_sub(RENEW_BEFORE);
    early.filter(|early| *early > now).unwrap_or(until)
}

/// Reads the files for one connection after the other. They can be on a file
/// system that does not answer: that takes one thread at most, none that a
/// request or a wipe needs, and no longer than [`READ_LIMIT`] of a caller.
#[derive(Clone)]
pub(crate) struct Reader {
    files: TlsFiles,
    tenant: OrgId,
    one: Arc<tokio::sync::Mutex<()>>,
}

const READ_LIMIT: Duration = Duration::from_secs(10);

impl Reader {
    pub(crate) fn new(files: TlsFiles, tenant: OrgId) -> Self {
        let one = Arc::default();
        Self { files, tenant, one }
    }

    pub(crate) async fn config(self) -> std::io::Result<Credential> {
        self.read(TlsFiles::config).await
    }

    pub(crate) async fn proof(self) -> std::io::Result<Proof> {
        self.read(TlsFiles::proof).await
    }

    async fn read<T: Send + 'static>(
        self,
        read: fn(&TlsFiles, OrgId) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let read = async {
            let alone = self.one.lock_owned().await;
            let read = move || {
                let _alone = alone;
                read(&self.files, self.tenant)
            };
            tokio::task::spawn_blocking(read).await
        };
        match tokio::time::timeout(READ_LIMIT, read).await {
            Ok(read) => read.map_err(std::io::Error::other)?,
            Err(_) => Err(no_answer()),
        }
    }
}

fn no_answer() -> std::io::Error {
    let why = "the certificate files cannot be read: no answer";
    std::io::Error::new(std::io::ErrorKind::TimedOut, why)
}

fn read(file: &std::path::Path) -> std::io::Result<Vec<u8>> {
    std::fs::read(file)
        .map_err(|e| std::io::Error::new(e.kind(), format!("{}: {e}", file.display())))
}

/// The host of `host:port`, as a certificate names it.
pub(crate) fn server_name(addr: &str) -> std::io::Result<rustls::pki_types::ServerName<'static>> {
    let host = addr.rsplit_once(':').map_or(addr, |(host, _)| host);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|e| std::io::Error::other(format!("{host}: {e}")))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_is_renewed_before_its_certificate_expires() {
        let at = |s| UNIX_EPOCH + Duration::from_secs(s);
        assert_eq!(renew_at(at(1000), at(1)), at(970));
        assert_eq!(renew_at(at(1000), at(969)), at(970));
        // Nobody replaced it.
        assert_eq!(renew_at(at(1000), at(970)), at(1000));
        assert_eq!(renew_at(at(10), at(1)), at(10));
    }

    #[test]
    fn some_of_the_files_are_not_a_choice_for_plaintext() {
        let file = || Some(PathBuf::from("x"));
        assert_eq!(TlsFiles::of(None, None, None), Ok(None));
        assert!(TlsFiles::of(file(), file(), file()).unwrap().is_some());
        let why = TlsFiles::of(file(), None, None).unwrap_err();
        assert!(why.ends_with("missing: certificate, key"), "{why}");
        assert!(TlsFiles::of(None, file(), file()).is_err());
        assert!(TlsFiles::of(file(), file(), None).is_err());
    }

    #[test]
    fn the_name_of_a_server_is_its_host() {
        let name = |addr| server_name(addr).unwrap().to_str().into_owned();
        assert_eq!(name("node1.example.org:9103"), "node1.example.org");
        assert_eq!(name("10.0.0.7:9103"), "10.0.0.7");
        assert_eq!(name("[::1]:9103"), "::1");
        assert!(server_name("no host:9103").is_err());
    }

    #[test]
    fn a_certificate_that_cannot_be_read_is_not_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("cert");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(made.unwrap().success());
        let files = TlsFiles::of(Some(fifo.clone()), Some(fifo.clone()), Some(fifo.clone()));
        let files = files.unwrap().unwrap();
        let (done, waits) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(files.tenant_within(Duration::from_millis(50))));
        let told = waits.recv_timeout(Duration::from_secs(5));
        // Lets whoever waits for the file go.
        let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
        let why = told.expect("it waits for the file").unwrap_err();
        assert_eq!(why.kind(), std::io::ErrorKind::TimedOut);
    }
}
