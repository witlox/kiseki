//! One real `kiseki-keyserver` per harnessed cluster (GH #109).
//!
//! A storage node has no system master key of its own: it fetches the
//! key from the keyserver over mTLS, presenting a `fabric` certificate,
//! and refuses all data until it has one. So every spawned
//! `kiseki-server` needs a keyserver to talk to. This fixture generates
//! a CA, a `keyserver`-role certificate for the keyserver and a
//! `fabric`-role certificate per node, starts the keyserver binary on a
//! port of its own, and hands each node its `KISEKI_KEYSERVER_*`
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
    extra_env: Mutex<Vec<(String, String)>>,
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

/// `kiseki-keyserver`: `KISEKI_KEYSERVER_BIN`, else `target/{release,debug}`.
fn find_keyserver_binary() -> Result<PathBuf, String> {
    find_binary("kiseki-keyserver", "KISEKI_KEYSERVER_BIN").map_err(|()| {
        "kiseki-keyserver binary not found. Build first: \
         `cargo build -p kiseki-keymanager --bin kiseki-keyserver` or set KISEKI_KEYSERVER_BIN"
            .into()
    })
}

/// Why the fixture rotates, as the audit record quotes it.
pub const ROTATION_REASON: &str = "quarterly rotation";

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

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let to = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

impl KeyserverFixture {
    /// Generate the certificates and the keyserver's material, without
    /// starting it (see [`Self::start_process`]).
    ///
    /// # Panics
    /// On certificate generation or tempdir failure (test fixture).
    #[must_use]
    pub fn prepare() -> Self {
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "kiseki-test-keyserver-ca");
        let ca_key = KeyPair::generate().unwrap();
        let ca_cert = ca_params.clone().self_signed(&ca_key).unwrap();
        Self::prepare_under(&ca_cert.pem(), Issuer::new(ca_params, ca_key))
    }

    /// As [`Self::prepare`], with the CA `issuer`, whose certificate is `ca`.
    fn prepare_under(ca: &str, issuer: Issuer<'static, KeyPair>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir for keyserver fixture");
        std::fs::write(dir.path().join("ca.pem"), ca).unwrap();
        let (cert, key) = leaf(
            &issuer,
            "kiseki-keyserver-1",
            "spiffe://cluster/keyserver/ks-1",
        );
        std::fs::write(dir.path().join("keyserver.pem"), cert).unwrap();
        std::fs::write(dir.path().join("keyserver.key"), key).unwrap();
        let addr = format!("127.0.0.1:{}", crate::steps::ports::lasting_port());
        Self {
            dir,
            addr,
            issuer,
            process: Mutex::new(None),
            shred_window_secs: None,
            extra_env: Mutex::default(),
        }
    }

    /// As [`Self::start`], for a cluster of another profile. It has the CA of the cluster's
    /// `certs`, as where somebody runs one: an admin shows one certificate to both.
    ///
    /// # Errors
    /// As [`Self::start`].
    pub async fn start_for(
        profile: &str,
        certs: Option<&crate::steps::mtls_certs::MtlsCerts>,
    ) -> Result<Self, String> {
        let mut f = match certs {
            Some(certs) => Self::prepare_under(certs.ca_pem_text(), certs.issuer()),
            None => Self::prepare(),
        };
        f.extra_env = Mutex::new(vec![("KISEKI_PROFILE".to_owned(), profile.to_owned())]);
        f.start_process().await?;
        Ok(f)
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
        let env = [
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
        .map(|(k, v)| (k.to_owned(), v));
        f.extra_env = Mutex::new(env.to_vec());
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
        let channel = self.channel_as(cn, ou, spiffe).await?;
        Ok(
            kiseki_proto::v1::tenant_key_store_service_client::TenantKeyStoreServiceClient::new(
                channel,
            ),
        )
    }

    async fn channel_as(
        &self,
        cn: &str,
        ou: Option<&str>,
        spiffe: Option<&str>,
    ) -> Result<tonic::transport::Channel, String> {
        let (cert_pem, key_pem) = self.mint_client(cn, ou, spiffe);
        let ca = std::fs::read_to_string(self.dir.path().join("ca.pem"))
            .map_err(|e| format!("read CA: {e}"))?;
        let tls = tonic::transport::ClientTlsConfig::new()
            .ca_certificate(tonic::transport::Certificate::from_pem(ca))
            .identity(tonic::transport::Identity::from_pem(cert_pem, key_pem))
            .domain_name("localhost");
        tonic::transport::Channel::from_shared(format!("https://{}", self.addr))
            .map_err(|e| e.to_string())?
            .tls_config(tls)
            .map_err(|e| e.to_string())?
            .connect()
            .await
            .map_err(|e| format!("connect {}: {e}", self.addr))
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
        // It counts at once that the nodes have nothing under a retired key. The production profile
        // refuses that.
        let extra = self.extra_env.lock().unwrap().clone();
        if !extra.iter().any(|(_, v)| v == "production") {
            cmd.env("KISEKI_KEYSERVER_RETIRED_KEEP_DAYS", "0");
        }
        if let Some(secs) = self.shred_window_secs {
            cmd.env("KISEKI_KEYSERVER_SHRED_WINDOW_SECS", secs.to_string());
        }
        cmd.envs(extra);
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

    /// Keep a backup of its data under `name`: it is stopped for that.
    ///
    /// # Errors
    /// The data cannot be copied, or it does not start again.
    pub async fn back_up(&self, name: &str) -> Result<(), String> {
        self.stop_process();
        let (data, copy) = (self.dir.path().join("data"), self.dir.path().join(name));
        copy_dir(&data, &copy).map_err(|e| format!("{}: {e}", copy.display()))?;
        self.start_process().await
    }

    /// Run on the backup `from`, and keep what it has now under `aside`.
    ///
    /// # Errors
    /// There is no such backup, or it does not start on it.
    pub async fn restore(&self, from: &str, aside: &str) -> Result<(), String> {
        self.stop_process();
        let dir = self.dir.path();
        let moved = std::fs::rename(dir.join("data"), dir.join(aside))
            .and_then(|()| std::fs::rename(dir.join(from), dir.join("data")));
        moved.map_err(|e| format!("{from}: {e}"))?;
        self.start_process().await
    }

    /// Rotate the system master key on this keyserver as an operator does
    /// (#367): `kiseki-admin keys rotate` with cluster admin `ops`'s
    /// certificate. The first address answers nothing, so the command must
    /// go on to the next. Returns the new epoch.
    ///
    /// # Errors
    /// The command failed or named no epoch.
    pub async fn rotate_system_key(&self) -> Result<u64, String> {
        let files = self.write_client_cert("ops", Some("admin"), None);
        let said = self.admin_keys(&["rotate", "--reason", ROTATION_REASON], &files)?;
        said["epoch"].as_u64().ok_or(format!("no epoch: {said}"))
    }

    /// Retire the system keys up to `epoch` as a cluster admin does (#365).
    ///
    /// # Errors
    /// The command failed.
    pub fn retire_system_keys(&self, epoch: u64) -> Result<serde_json::Value, String> {
        let files = self.write_client_cert("ops", Some("admin"), None);
        let args = ["retire", "--up-to", &epoch.to_string(), "--reason", "old"];
        self.admin_keys(&args, &files)
    }

    /// Start again, with the management services of the storage nodes at `addrs`, whose CA is its
    /// own ([`Self::start_for`]): it records there, and asks them before it destroys keys.
    ///
    /// # Errors
    /// As [`Self::start_process`].
    pub async fn ask_nodes(&self, addrs: &[String]) -> Result<(), String> {
        self.stop_process();
        let of_nodes = ("KISEKI_KEYSERVER_AUDIT_ADDRS".to_owned(), addrs.join(","));
        self.extra_env.lock().unwrap().push(of_nodes);
        self.start_process().await
    }

    /// Destroy the keys of a retirement as a cluster admin does (#365).
    ///
    /// # Errors
    /// The command failed.
    pub fn destroy_system_keys(&self, retirement: &str) -> Result<serde_json::Value, String> {
        let files = self.write_client_cert("ops", Some("admin"), None);
        let why = ["--reason", "old", "--yes"];
        let args = [&["destroy", "--retirement", retirement][..], &why].concat();
        self.admin_keys(&args, &files)
    }

    /// Whether it gives the system key of `epoch` to a storage node, or why not.
    ///
    /// # Errors
    /// It does not accept the connection.
    pub async fn gives_out(&self, epoch: u64) -> Result<Result<(), String>, String> {
        let node = "spiffe://cluster/fabric/127.0.0.1";
        let channel = self.channel_as("kiseki-node-1", None, Some(node)).await?;
        let mut client =
            kiseki_proto::v1::key_manager_service_client::KeyManagerServiceClient::new(channel);
        let request = kiseki_proto::v1::FetchMasterKeyRequest {
            epoch: Some(kiseki_proto::v1::KeyEpoch { value: epoch }),
        };
        let given = client.fetch_master_key(request).await;
        Ok(given.map(drop).map_err(|e| e.message().to_owned()))
    }

    /// Crypto-shred `tenant` on this keyserver (I-K15) as its admin does
    /// (#363, D26a): `kiseki-admin keys shred` with a certificate whose SAN
    /// names the tenant and whose OU is `tenant-admin`.
    ///
    /// # Errors
    /// The command failed.
    pub async fn shred_tenant_keys(&self, tenant: kiseki_common::ids::OrgId) -> Result<(), String> {
        let id = tenant.0.to_string();
        let files = self.tenant_admin(tenant);
        // This keyserver has no storage node to ask what has to be retained.
        let unchecked = ["--without-hold-check", "--reason", "closed"];
        let args = [&["shred", &id, "--yes"][..], &unchecked].concat();
        self.admin_keys(&args, &files).map(drop)
    }

    fn tenant_admin(&self, tenant: kiseki_common::ids::OrgId) -> (PathBuf, PathBuf, PathBuf) {
        let id = tenant.0;
        self.write_client_cert(
            &format!("tenant-{id}"),
            Some("tenant-admin"),
            Some(&format!("spiffe://kiseki/tenant/{id}")),
        )
    }

    /// Rotate the key of `tenant` as the admin of `by` does, or a cluster admin without one:
    /// `kiseki-admin keys rotate-tenant`. Returns the new epoch.
    ///
    /// # Errors
    /// The command failed or named no epoch.
    pub fn rotate_tenant_key(
        &self,
        tenant: kiseki_common::ids::OrgId,
        by: Option<kiseki_common::ids::OrgId>,
    ) -> Result<u64, String> {
        let files = match by {
            Some(by) => self.tenant_admin(by),
            None => self.write_client_cert("ops", Some("admin"), None),
        };
        let id = tenant.0.to_string();
        let args = ["rotate-tenant", &id, "--reason", ROTATION_REASON];
        let said = self.admin_keys(&args, &files)?;
        said["epoch"].as_u64().ok_or(format!("no epoch: {said}"))
    }

    /// The epochs of the key of `tenant`, as `kiseki-admin keys status` tells its admin.
    ///
    /// # Errors
    /// The command failed or named no epochs.
    pub fn tenant_key_epochs(&self, tenant: kiseki_common::ids::OrgId) -> Result<Vec<u64>, String> {
        let args = ["status", "--tenant", &tenant.0.to_string()];
        let said = self.admin_keys(&args, &self.tenant_admin(tenant))?;
        let epochs = said["epochs"].as_array().ok_or(format!("none: {said}"))?;
        Ok(epochs.iter().filter_map(|e| e.as_u64()).collect())
    }

    /// What `kiseki-admin --json keys <args>` answers, asked with the CA,
    /// certificate and key in `files`.
    fn admin_keys(
        &self,
        args: &[&str],
        (ca, cert, key): &(PathBuf, PathBuf, PathBuf),
    ) -> Result<serde_json::Value, String> {
        let out = std::process::Command::new(find_admin_binary()?)
            .env_clear()
            .args(["--json", "keys"])
            .args(args)
            .args(["--keyserver", &format!("127.0.0.1:1,{}", self.addr)])
            .arg("--ca")
            .arg(ca)
            .arg("--cert")
            .arg(cert)
            .arg("--key")
            .arg(key)
            .output()
            .map_err(|e| format!("run kiseki-admin: {e}"))?;
        let said = String::from_utf8_lossy(&out.stdout);
        serde_json::from_str(said.trim()).map_err(|_| {
            let err = String::from_utf8_lossy(&out.stderr);
            format!("kiseki-admin keys {args:?}: {}: {said}{err}", out.status)
        })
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
