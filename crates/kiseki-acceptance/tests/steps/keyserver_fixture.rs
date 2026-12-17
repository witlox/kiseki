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
    if let Ok(p) = std::env::var("KISEKI_KEYSERVER_BIN") {
        let path = PathBuf::from(p);
        if path.exists() {
            return Ok(path);
        }
    }
    // Next to the server binary the harness uses, if that is pinned.
    if let Ok(p) = std::env::var("KISEKI_SERVER_BIN") {
        if let Some(dir) = Path::new(&p).parent() {
            let candidate = dir.join("kiseki-keyserver");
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
        let candidate = workspace
            .join("target")
            .join(profile)
            .join("kiseki-keyserver");
        if candidate.exists() {
            return Ok(candidate);
        }
    }
    Err("kiseki-keyserver binary not found. Build first: \
         `cargo build -p kiseki-keymanager --bin kiseki-keyserver` or set KISEKI_KEYSERVER_BIN"
        .into())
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
        }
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

    /// Crypto-shred `tenant` on this keyserver (I-K15), as storage node 1:
    /// `ShredTenantKeys` admits a `fabric` certificate.
    ///
    /// # Errors
    /// The keyserver did not answer or refused.
    pub async fn shred_tenant_keys(&self, tenant: kiseki_common::ids::OrgId) -> Result<(), String> {
        let env: std::collections::HashMap<String, String> = self.node_env(1).into_iter().collect();
        let path = |k: &str| std::path::PathBuf::from(&env[k]);
        let cfg = kiseki_keymanager::keyserver_client::KeyserverClientConfig {
            addrs: vec![self.addr.clone()],
            ca_path: path("KISEKI_KEYSERVER_CA_PATH"),
            cert_path: path("KISEKI_KEYSERVER_CERT_PATH"),
            key_path: path("KISEKI_KEYSERVER_KEY_PATH"),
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
