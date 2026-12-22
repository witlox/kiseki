//! One real `kiseki-keyserver` per harnessed cluster (GH #109).
//!
//! A storage node has no system master key of its own: it fetches the
//! key from the keyserver over mTLS, presenting a `fabric` certificate,
//! and refuses all data until it has one. So every spawned
//! `kiseki-server` needs a keyserver to talk to. This fixture generates
//! a CA, a `keyserver`-role certificate for the keyserver and a
//! `fabric`-role certificate per node, starts the keyserver binary on an
//! ephemeral port, and hands each node its `KISEKI_KEYSERVER_*`
//! environment.
//!
//! The certificates here are used only between storage nodes and the
//! keyserver. A plaintext cluster's data plane stays plaintext
//! (owner decision, 2026-12-16).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rcgen::{CertificateParams, Issuer, KeyPair, SanType};
use tempfile::TempDir;

/// A running single-member keyserver plus the certificates around it.
pub struct KeyserverFixture {
    dir: TempDir,
    addr: String,
    issuer: Issuer<'static, KeyPair>,
    process: Mutex<Option<Child>>,
    /// D26a objection window passed to the keyserver; `None` keeps its
    /// 24 h default.
    shred_window_secs: Option<u64>,
    /// More environment for the keyserver process.
    extra_env: Vec<(String, String)>,
}

impl Drop for KeyserverFixture {
    fn drop(&mut self) {
        if let Some(mut c) = self.process.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn leaf(issuer: &Issuer<'static, KeyPair>, cn: &str, spiffe: &str) -> (String, String) {
    let mut p = CertificateParams::new(Vec::<String>::new()).unwrap();
    p.is_ca = rcgen::IsCa::NoCa;
    p.distinguished_name.push(rcgen::DnType::CommonName, cn);
    p.subject_alt_names
        .push(SanType::DnsName("localhost".try_into().unwrap()));
    p.subject_alt_names
        .push(SanType::IpAddress("127.0.0.1".parse().unwrap()));
    p.subject_alt_names
        .push(SanType::URI(spiffe.try_into().unwrap()));
    let key = KeyPair::generate().unwrap();
    let cert = p.signed_by(&key, issuer).unwrap();
    (cert.pem(), key.serialize_pem())
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .expect("ephemeral port")
}

/// `kiseki-keyserver`: `KISEKI_KEYSERVER_BIN`, else `target/{release,debug}`.
fn find_keyserver_binary() -> Result<PathBuf, String> {
    find_binary("kiseki-keyserver", "KISEKI_KEYSERVER_BIN").map_err(|()| {
        "kiseki-keyserver binary not found. Build first: \
         `cargo build -p kiseki-keymanager --bin kiseki-keyserver` or set KISEKI_KEYSERVER_BIN"
            .into()
    })
}

/// `kiseki-admin`, found as `kiseki-keyserver` is (`KISEKI_ADMIN_BIN`).
///
/// # Errors
/// The binary is not built.
pub fn find_admin_binary() -> Result<PathBuf, String> {
    find_binary("kiseki-admin", "KISEKI_ADMIN_BIN").map_err(|()| {
        "kiseki-admin binary not found. Build first: `cargo build -p kiseki-server` \
         or set KISEKI_ADMIN_BIN"
            .into()
    })
}

/// `name`: the path in `env_var`, else next to `KISEKI_SERVER_BIN`, else
/// `target/{release,debug}`.
fn find_binary(name: &str, env_var: &str) -> Result<PathBuf, ()> {
    if let Ok(p) = std::env::var(env_var) {
        let path = PathBuf::from(p);
        if path.exists() {
            return Ok(path);
        }
    }
    // Next to the server binary the harness uses, if that is pinned.
    if let Ok(p) = std::env::var("KISEKI_SERVER_BIN") {
        if let Some(dir) = Path::new(&p).parent() {
            let candidate = dir.join(name);
            if candidate.exists() {
                return Ok(candidate);
            }
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace = manifest
        .ancestors()
        .find(|p| p.join("Cargo.lock").exists())
        .unwrap_or(manifest.as_path());
    for profile in ["release", "debug"] {
        let candidate = workspace.join("target").join(profile).join(name);
        if candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(())
}

impl KeyserverFixture {
    /// Generate the certificates and the keyserver's material, without
    /// starting it (see [`Self::start_process`]).
    ///
    /// # Panics
    /// On certificate generation or tempdir failure (test fixture).
    #[must_use]
    pub fn prepare() -> Self {
        let dir = tempfile::tempdir().expect("tempdir for keyserver fixture");
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "kiseki-test-keyserver-ca");
        let ca_key = KeyPair::generate().unwrap();
        let ca_cert = ca_params.clone().self_signed(&ca_key).unwrap();
        std::fs::write(dir.path().join("ca.pem"), ca_cert.pem()).unwrap();
        let issuer = Issuer::new(ca_params, ca_key);
        let (cert, key) = leaf(
            &issuer,
            "kiseki-keyserver-1",
            "spiffe://cluster/keyserver/ks-1",
        );
        std::fs::write(dir.path().join("keyserver.pem"), cert).unwrap();
        std::fs::write(dir.path().join("keyserver.key"), key).unwrap();
        let addr = format!("127.0.0.1:{}", free_port());
        Self {
            dir,
            addr,
            issuer,
            process: Mutex::new(None),
            shred_window_secs: None,
            extra_env: Vec::new(),
        }
    }

    /// As [`Self::start`], with a D26a break-glass objection window of
    /// `secs` instead of 24 h.
    ///
    /// # Errors
    /// As [`Self::start`].
    pub async fn start_with_shred_window(secs: u64) -> Result<Self, String> {
        let mut f = Self::prepare();
        f.shred_window_secs = Some(secs);
        f.start_process().await?;
        Ok(f)
    }

    /// As [`Self::start`], recording key operations (I-A7) in the audit log
    /// of the storage nodes at `addrs`. Their cluster has its own CA, so
    /// the keyserver reaches them with `cert` from that CA.
    ///
    /// # Errors
    /// As [`Self::start`].
    ///
    /// # Panics
    /// On write failure (test fixture).
    pub async fn start_recording_at(
        addrs: &[String],
        ca: &Path,
        cert: &crate::steps::mtls_certs::TenantClientCert,
    ) -> Result<Self, String> {
        let mut f = Self::prepare();
        let (cert_path, key_path) = (
            f.dir.path().join("audit.pem"),
            f.dir.path().join("audit.key"),
        );
        std::fs::write(&cert_path, &cert.cert_pem).unwrap();
        std::fs::write(&key_path, &cert.key_pem).unwrap();
        f.extra_env = [
            ("KISEKI_KEYSERVER_AUDIT_ADDRS", addrs.join(",")),
            ("KISEKI_KEYSERVER_AUDIT_CA_PATH", ca.display().to_string()),
            (
                "KISEKI_KEYSERVER_AUDIT_CERT_PATH",
                cert_path.display().to_string(),
            ),
            (
                "KISEKI_KEYSERVER_AUDIT_KEY_PATH",
                key_path.display().to_string(),
            ),
        ]
        .map(|(k, v)| (k.to_owned(), v))
        .to_vec();
        f.start_process().await?;
        Ok(f)
    }

    /// A `TenantKeyStoreService` client presenting a certificate this
    /// fixture's CA signs: `cn` as its subject, `admin` adding OU=admin,
    /// and `spiffe` as its one URI SAN.
    ///
    /// # Errors
    /// The keyserver did not accept the connection.
    ///
    /// # Panics
    /// On certificate generation failure (test fixture).
    pub async fn tenant_store_client(
        &self,
        cn: &str,
        ou: Option<&str>,
        spiffe: Option<&str>,
    ) -> Result<
        kiseki_proto::v1::tenant_key_store_service_client::TenantKeyStoreServiceClient<
            tonic::transport::Channel,
        >,
        String,
    > {
        let (cert_pem, key_pem) = self.mint_client(cn, ou, spiffe);
        let ca = std::fs::read_to_string(self.dir.path().join("ca.pem"))
            .map_err(|e| format!("read CA: {e}"))?;
        let tls = tonic::transport::ClientTlsConfig::new()
            .ca_certificate(tonic::transport::Certificate::from_pem(ca))
            .identity(tonic::transport::Identity::from_pem(cert_pem, key_pem))
            .domain_name("localhost");
        let ch = tonic::transport::Channel::from_shared(format!("https://{}", self.addr))
            .map_err(|e| e.to_string())?
            .tls_config(tls)
            .map_err(|e| e.to_string())?
            .connect()
            .await
            .map_err(|e| format!("connect {}: {e}", self.addr))?;
        Ok(kiseki_proto::v1::tenant_key_store_service_client::TenantKeyStoreServiceClient::new(ch))
    }

    /// A client certificate signed by this keyserver's CA: CN `cn`, the
    /// subject OU `ou` if given (`admin` for a cluster admin,
    /// `tenant-admin` for a tenant admin, D26a-ii), and the SAN URI
    /// `spiffe` if given.
    fn mint_client(&self, cn: &str, ou: Option<&str>, spiffe: Option<&str>) -> (String, String) {
        let mut p = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        p.distinguished_name.push(rcgen::DnType::CommonName, cn);
        if let Some(ou) = ou {
            p.distinguished_name
                .push(rcgen::DnType::OrganizationalUnitName, ou);
        }
        if let Some(uri) = spiffe {
            p.subject_alt_names
                .push(SanType::URI(uri.try_into().unwrap()));
        }
        let key = KeyPair::generate().unwrap();
        let cert = p.signed_by(&key, &self.issuer).unwrap();
        (cert.pem(), key.serialize_pem())
    }

    /// As [`Self::mint_client`], written to files for a CLI: the CA, the
    /// certificate and the key paths, in that order.
    ///
    /// # Panics
    /// On certificate generation or write failure (test fixture).
    #[must_use]
    pub fn write_client_cert(
        &self,
        cn: &str,
        ou: Option<&str>,
        spiffe: Option<&str>,
    ) -> (PathBuf, PathBuf, PathBuf) {
        let (cert, key) = self.mint_client(cn, ou, spiffe);
        let cert_path = self.dir.path().join(format!("client-{cn}.pem"));
        let key_path = self.dir.path().join(format!("client-{cn}.key"));
        std::fs::write(&cert_path, cert).unwrap();
        std::fs::write(&key_path, key).unwrap();
        (self.dir.path().join("ca.pem"), cert_path, key_path)
    }

    /// Prepare and start; wait until the keyserver accepts connections.
    ///
    /// # Errors
    /// Binary missing, or the keyserver exited or never listened.
    pub async fn start() -> Result<Self, String> {
        let f = Self::prepare();
        f.start_process().await?;
        Ok(f)
    }

    /// Start (or restart) the keyserver process.
    ///
    /// # Errors
    /// Binary missing, or the keyserver exited or never listened.
    pub async fn start_process(&self) -> Result<(), String> {
        let binary = find_keyserver_binary()?;
        let d = self.dir.path();
        let log = match std::env::var_os("KISEKI_HARNESS_LOG_DIR") {
            Some(dir) => std::fs::File::create(
                Path::new(&dir).join(format!("keyserver-{}.log", self.addr.replace(':', "-"))),
            )
            .map_or_else(|_| Stdio::null(), Stdio::from),
            None => Stdio::null(),
        };
        let mut cmd = Command::new(&binary);
        cmd.env_clear()
            .env("KISEKI_KEYSERVER_NODE_ID", "1")
            .env("KISEKI_KEYSERVER_GRPC_ADDR", &self.addr)
            .env("KISEKI_DATA_DIR", d.join("data"))
            .env("KISEKI_CA_PATH", d.join("ca.pem"))
            .env("KISEKI_CERT_PATH", d.join("keyserver.pem"))
            .env("KISEKI_KEY_PATH", d.join("keyserver.key"))
            .env("RUST_LOG", "warn")
            .stdout(Stdio::null())
            .stderr(log);
        // A test keyserver: the production profile would refuse the short
        // break-glass windows these scenarios use (D26a-iv).
        cmd.env("KISEKI_PROFILE", "test");
        if let Some(secs) = self.shred_window_secs {
            cmd.env("KISEKI_KEYSERVER_SHRED_WINDOW_SECS", secs.to_string());
        }
        cmd.envs(self.extra_env.iter().cloned());
        // Tied to the test binary's lifetime like the server children
        // (cucumber exits without running Drop on failure).
        crate::steps::cluster_harness::install_pdeathsig(&mut cmd);
        let mut child = crate::steps::cluster_harness::supervisor::spawn(cmd)
            .map_err(|e| format!("spawn {}: {e}", binary.display()))?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if tokio::net::TcpStream::connect(&self.addr).await.is_ok() {
                break;
            }
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!("kiseki-keyserver exited early: {status}"));
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                return Err(format!(
                    "kiseki-keyserver not listening on {} within 30s",
                    self.addr
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        *self.process.lock().unwrap() = Some(child);
        Ok(())
    }

    /// Stop the keyserver process (its data dir survives).
    pub fn stop_process(&self) {
        if let Some(mut c) = self.process.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// Rotate the system master key on this keyserver (GH #358), as the
    /// keyserver itself: `RotateSystemKey` admits only the `keyserver`
    /// role, so the call presents the keyserver's own certificate.
    /// Returns the new epoch.
    ///
    /// # Errors
    /// The keyserver did not answer or refused.
    pub async fn rotate_system_key(&self) -> Result<u64, String> {
        let d = self.dir.path();
        let cfg = kiseki_keymanager::keyserver_client::KeyserverClientConfig {
            addrs: vec![self.addr.clone()],
            ca_path: d.join("ca.pem"),
            cert_path: d.join("keyserver.pem"),
            key_path: d.join("keyserver.key"),
        };
        let mut client = kiseki_keymanager::keyserver_client::connect(&cfg, &self.addr).await?;
        let resp = client
            .rotate_system_key(kiseki_proto::v1::RotateSystemKeyRequest {
                triggered_by: "kiseki-acceptance (GH #358)".into(),
            })
            .await
            .map_err(|s| format!("RotateSystemKey: {}", s.message()))?
            .into_inner();
        resp.new_epoch
            .map(|e| e.value)
            .ok_or_else(|| "RotateSystemKey returned no epoch".into())
    }

    /// Crypto-shred `tenant` on this keyserver (I-K15), as the tenant
    /// itself: since D26a `ShredTenantKeys` admits only a certificate
    /// whose one `spiffe://kiseki/tenant/<uuid>` SAN names the tenant,
    /// and since D26a-ii only its admin's (`OU=tenant-admin`).
    ///
    /// # Errors
    /// The keyserver did not answer or refused.
    ///
    /// # Panics
    /// On certificate generation or write failure (test fixture).
    pub async fn shred_tenant_keys(&self, tenant: kiseki_common::ids::OrgId) -> Result<(), String> {
        let env: std::collections::HashMap<String, String> = self.node_env(1).into_iter().collect();
        let d = self.dir.path();
        let (cert_path, key_path) = (
            d.join(format!("tenant-{}.pem", tenant.0)),
            d.join(format!("tenant-{}.key", tenant.0)),
        );
        // D26a-ii: the tenant's admin shreds, not a workload.
        let (c, k) = self.mint_client(
            &format!("tenant-{}", tenant.0),
            Some("tenant-admin"),
            Some(&format!("spiffe://kiseki/tenant/{}", tenant.0)),
        );
        std::fs::write(&cert_path, c).unwrap();
        std::fs::write(&key_path, k).unwrap();
        let cfg = kiseki_keymanager::keyserver_client::KeyserverClientConfig {
            addrs: vec![self.addr.clone()],
            ca_path: std::path::PathBuf::from(&env["KISEKI_KEYSERVER_CA_PATH"]),
            cert_path,
            key_path,
        };
        kiseki_keymanager::keyserver_client::shred_tenant_keys(&cfg, tenant)
            .await
            .map_err(|e| format!("ShredTenantKeys: {e}"))
    }

    /// `host:port` the keyserver listens on.
    #[must_use]
    pub fn addr(&self) -> &str {
        &self.addr
    }

    /// The `KISEKI_KEYSERVER_*` environment for storage node `node_id`,
    /// minting its `fabric` certificate on first use.
    ///
    /// # Panics
    /// On certificate generation or write failure (test fixture).
    #[must_use]
    pub fn node_env(&self, node_id: u64) -> Vec<(String, String)> {
        let d = self.dir.path();
        let cert = d.join(format!("node-{node_id}.pem"));
        let key = d.join(format!("node-{node_id}.key"));
        if !cert.exists() {
            let (c, k) = leaf(
                &self.issuer,
                &format!("kiseki-node-{node_id}"),
                &format!("spiffe://cluster/fabric/node-{node_id}"),
            );
            std::fs::write(&cert, c).unwrap();
            std::fs::write(&key, k).unwrap();
        }
        let s = |p: &Path| p.to_string_lossy().into_owned();
        vec![
            ("KISEKI_KEYSERVER_ADDRS".into(), self.addr.clone()),
            ("KISEKI_KEYSERVER_CA_PATH".into(), s(&d.join("ca.pem"))),
            ("KISEKI_KEYSERVER_CERT_PATH".into(), s(&cert)),
            ("KISEKI_KEYSERVER_KEY_PATH".into(), s(&key)),
        ]
    }
}
