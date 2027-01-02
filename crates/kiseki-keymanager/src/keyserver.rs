//! `kiseki-keyserver`: one member of the system key manager's Raft group
//! (ADR-007, GH #109) and of the Internal-mode tenant key group (ADR-028
//! §6, GH #332). Both groups share one Raft port, each under its own
//! group id, log and at-rest key.
//!
//! Runs on dedicated nodes, separate from storage nodes. It holds the
//! system master keys in memory, keeps its Raft log sealed at rest with a
//! node-local key, replicates over mTLS only, and serves
//! `KeyManagerService` over mTLS only. There is no plaintext mode and no
//! in-memory mode: a keyserver that cannot persist sealed or cannot
//! authenticate its peers refuses to start.
//!
//! Configuration is read from the environment ([`KeyserverConfig::from_env`]):
//!
//! | Variable | Meaning |
//! |---|---|
//! | `KISEKI_KEYSERVER_NODE_ID` | This member's id (required, non-zero) |
//! | `KISEKI_KEYSERVER_PEERS` | `id=host:port,…` Raft addresses of every member, this one included; unset for a single member |
//! | `KISEKI_KEYSERVER_GRPC_ADDR` | `KeyManagerService` listener, default `0.0.0.0:9400` |
//! | `KISEKI_DATA_DIR` | Where the sealed Raft log lives (required) |
//! | `KISEKI_CA_PATH`, `KISEKI_CERT_PATH`, `KISEKI_KEY_PATH` | Cluster CA, this member's certificate and key (required) |
//! | `KISEKI_CRL_PATH` | Optional CRL applied to inbound Raft connections |
//! | `KISEKI_KEYSERVER_AUDIT_ADDRS` | The storage nodes' management addresses, `host:port,…`, where key rotations and shreds are recorded before they run (I-A7). Required under the production profile |
//! | `KISEKI_KEYSERVER_AUDIT_CA_PATH`, `…_CERT_PATH`, `…_KEY_PATH` | TLS material for those connections if the storage cluster has another CA; all three or none |
//! | `KISEKI_SPIFFE_SOCKET` | Optional node-identity source, as on storage nodes |

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use kiseki_proto::v1::key_manager_service_server::KeyManagerServiceServer;
use kiseki_proto::v1::tenant_key_store_service_server::TenantKeyStoreServiceServer;
use kiseki_transport::config::TlsConfig;
use kiseki_transport::roles::{cluster_role_id, ROLE_KEYSERVER};
use tonic::transport::Server;

use crate::destruction;
use crate::grpc::KeyManagerGrpc;
use crate::key_audit::{
    now_ms, ForwardedKeyAudit, KeyAudit, KeyEventKind, KeyRecord, LogOnlyKeyAudit,
};
use crate::keyserver_client::KeyserverClientConfig;
use crate::node_identity::{select_node_identity, NodeIdentityInputs};
use crate::raft::openraft_store::GroupKind;
use crate::raft::{KeyGroupStorage, KeyGroupTls, OpenRaftKeyStore};
use crate::tenant_grpc::TenantKeyStoreGrpc;
use crate::tenant_keys::TenantKeyGroup;
use kiseki_common::profile::Profile;
use kiseki_crypto::onlookers::{watch, Sign, Told};

/// Default `KeyManagerService` listener.
pub const DEFAULT_GRPC_ADDR: &str = "0.0.0.0:9400";

/// A keyserver's configuration.
#[derive(Debug, Clone)]
pub struct KeyserverConfig {
    /// This member's Raft id.
    pub node_id: u64,
    /// Raft address of every member, this one included. Empty for a
    /// single-member group.
    pub peers: BTreeMap<u64, String>,
    /// `KeyManagerService` listener.
    pub grpc_addr: SocketAddr,
    /// Sealed Raft log location.
    pub data_dir: PathBuf,
    /// Cluster CA PEM.
    pub ca_path: PathBuf,
    /// This member's certificate chain PEM.
    pub cert_path: PathBuf,
    /// This member's private key PEM.
    pub key_path: PathBuf,
    /// Optional CRL PEM.
    pub crl_path: Option<PathBuf>,
    /// Optional SPIFFE SVID key path (node identity).
    pub spiffe_path: Option<PathBuf>,
    /// D26a objection window for a break-glass shred
    /// (`KISEKI_KEYSERVER_SHRED_WINDOW_SECS`, default 24 h).
    pub shred_window: std::time::Duration,
    /// ADR-003 Rev 3: how long nobody may have anything under a retired system key
    /// (`KISEKI_KEYSERVER_RETIRED_KEEP_DAYS`, default 7).
    pub retired_keep: std::time::Duration,
    /// The deployment profile (`KISEKI_PROFILE`, unset = production).
    pub profile: kiseki_common::profile::Profile,
    /// Where key-lifecycle records are committed (I-A7); `None` only under
    /// the test and dev profiles, which then log them.
    pub audit: Option<KeyserverClientConfig>,
}

/// Why a keyserver refused to start.
#[derive(Debug, thiserror::Error)]
pub enum KeyserverError {
    /// A required setting is missing or malformed.
    #[error("keyserver config: {0}")]
    Config(String),
    /// TLS material could not be read or parsed.
    #[error("keyserver TLS: {0}")]
    Tls(String),
    /// No node identity to derive the at-rest key from.
    #[error("keyserver has no node identity (set KISEKI_KEY_PATH or KISEKI_SPIFFE_SOCKET)")]
    NoIdentity,
    /// The key group refused to start.
    #[error("key group: {0}")]
    KeyGroup(#[from] crate::error::KeyManagerError),
    /// This member's Raft address cannot be listened on.
    #[error("keyserver Raft listener: {0}")]
    Listen(String),
    /// A group's core has ended by itself.
    #[error("the {0} key group has stopped: {1}")]
    Ended(&'static str, String),
    /// The gRPC server failed.
    #[error("keyserver gRPC: {0}")]
    Serve(String),
}

fn required(get: &dyn Fn(&str) -> Option<String>, name: &str) -> Result<String, KeyserverError> {
    get(name)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| KeyserverError::Config(format!("{name} is required")))
}

/// Parse `id=host:port,…`.
fn parse_peers(raw: &str) -> Result<BTreeMap<u64, String>, KeyserverError> {
    let mut peers = BTreeMap::new();
    for part in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (id, addr) = part.split_once('=').ok_or_else(|| {
            KeyserverError::Config(format!(
                "KISEKI_KEYSERVER_PEERS entry {part:?} is not id=host:port"
            ))
        })?;
        let id: u64 = id.trim().parse().map_err(|_| {
            KeyserverError::Config(format!("KISEKI_KEYSERVER_PEERS id {id:?} is not a number"))
        })?;
        if peers.insert(id, addr.trim().to_owned()).is_some() {
            return Err(KeyserverError::Config(format!(
                "KISEKI_KEYSERVER_PEERS lists id {id} twice"
            )));
        }
    }
    if let Some((one, other)) = kiseki_raft::share_an_address(&peers) {
        return Err(KeyserverError::Config(format!(
            "KISEKI_KEYSERVER_PEERS has the same address for {one} and {other}"
        )));
    }
    Ok(peers)
}

/// The audit addresses and the TLS material to reach them with.
fn audit_target(
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<KeyserverClientConfig>, KeyserverError> {
    let set = |name: &str| get(name).filter(|v| !v.trim().is_empty());
    let addrs: Vec<String> = set("KISEKI_KEYSERVER_AUDIT_ADDRS")
        .unwrap_or_default()
        .split(',')
        .map(|a| a.trim().to_owned())
        .filter(|a| !a.is_empty())
        .collect();
    if addrs.is_empty() {
        return Ok(None);
    }
    for a in &addrs {
        if a.rsplit_once(':')
            .is_none_or(|(_, p)| p.parse::<u16>().is_err())
        {
            return Err(KeyserverError::Config(format!(
                "KISEKI_KEYSERVER_AUDIT_ADDRS entry {a:?} is not host:port"
            )));
        }
        crate::keyserver_client::server_name(a)
            .map_err(|e| KeyserverError::Config(format!("KISEKI_KEYSERVER_AUDIT_ADDRS: {e}")))?;
    }
    let own = [
        "KISEKI_KEYSERVER_AUDIT_CA_PATH",
        "KISEKI_KEYSERVER_AUDIT_CERT_PATH",
        "KISEKI_KEYSERVER_AUDIT_KEY_PATH",
    ]
    .map(set);
    let [ca_path, cert_path, key_path] = match own {
        [Some(ca), Some(cert), Some(key)] => [ca, cert, key],
        [None, None, None] => [
            required(get, "KISEKI_CA_PATH")?,
            required(get, "KISEKI_CERT_PATH")?,
            required(get, "KISEKI_KEY_PATH")?,
        ],
        _ => {
            return Err(KeyserverError::Config(
                "set all three KISEKI_KEYSERVER_AUDIT_{CA,CERT,KEY}_PATH or none".into(),
            ))
        }
    };
    Ok(Some(KeyserverClientConfig {
        addrs,
        ca_path: ca_path.into(),
        cert_path: cert_path.into(),
        key_path: key_path.into(),
    }))
}

fn retired_keep(
    get: &dyn Fn(&str) -> Option<String>,
    is_production: bool,
) -> Result<std::time::Duration, KeyserverError> {
    const NAME: &str = "KISEKI_KEYSERVER_RETIRED_KEEP_DAYS";
    // A node's count can be two days old. All that count at the end began after the quiet days did.
    const AT_LEAST: u16 = 3;
    let days = match get(NAME) {
        Some(raw) if !raw.trim().is_empty() => raw.trim().parse::<u16>().map_err(|_| {
            KeyserverError::Config(format!(
                "{NAME} must be a whole number of days, 65535 at most"
            ))
        })?,
        _ => return Ok(crate::retirement::DEFAULT_RETIRED_KEEP),
    };
    if days < AT_LEAST && is_production {
        return Err(KeyserverError::Config(format!(
            "{NAME} is at least {AT_LEAST} under the production profile"
        )));
    }
    Ok(std::time::Duration::from_secs(u64::from(days) * 86_400))
}

impl KeyserverConfig {
    /// Read the configuration from the process environment.
    ///
    /// # Errors
    /// A required variable is missing or malformed.
    pub fn from_env() -> Result<Self, KeyserverError> {
        Self::from_lookup(&|k| std::env::var(k).ok())
    }

    /// Read the configuration through `get` (the environment, or a map
    /// in tests).
    ///
    /// # Errors
    /// A required variable is missing or malformed.
    pub fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> Result<Self, KeyserverError> {
        let node_id: u64 = required(get, "KISEKI_KEYSERVER_NODE_ID")?
            .parse()
            .ok()
            .filter(|n| *n != 0)
            .ok_or_else(|| {
                KeyserverError::Config("KISEKI_KEYSERVER_NODE_ID must be a non-zero integer".into())
            })?;
        let peers = match get("KISEKI_KEYSERVER_PEERS") {
            Some(raw) if !raw.trim().is_empty() => parse_peers(&raw)?,
            _ => BTreeMap::new(),
        };
        if !peers.is_empty() && !peers.contains_key(&node_id) {
            return Err(KeyserverError::Config(format!(
                "KISEKI_KEYSERVER_PEERS does not list this member ({node_id})"
            )));
        }
        let profile = kiseki_common::profile::Profile::parse(
            get(kiseki_common::profile::Profile::ENV).as_deref(),
        )
        .map_err(KeyserverError::Config)?;
        let shred_window = match get("KISEKI_KEYSERVER_SHRED_WINDOW_SECS") {
            Some(raw) if !raw.trim().is_empty() => {
                std::time::Duration::from_secs(raw.trim().parse().map_err(|_| {
                    KeyserverError::Config(
                        "KISEKI_KEYSERVER_SHRED_WINDOW_SECS must be a whole number of seconds"
                            .into(),
                    )
                })?)
            }
            _ => crate::tenant_grpc::DEFAULT_SHRED_WINDOW,
        };
        // D26a-iv (owner decision, 2026-12-19): under production a window
        // below 24 h stops the keyserver; test and dev may shorten it.
        if profile.is_production() && shred_window < crate::tenant_grpc::DEFAULT_SHRED_WINDOW {
            return Err(KeyserverError::Config(format!(
                "KISEKI_KEYSERVER_SHRED_WINDOW_SECS={} is below D26a's 24 h; refused under \
                 the production profile (set KISEKI_PROFILE=test|dev to shorten it)",
                shred_window.as_secs()
            )));
        }
        let retired_keep = retired_keep(get, profile.is_production())?;
        let audit = audit_target(get)?;
        // ADR-057 §3: a deployment with no audit log fails to start.
        if audit.is_none() && profile.is_production() {
            return Err(KeyserverError::Config(
                "KISEKI_KEYSERVER_AUDIT_ADDRS is required under the production profile: key \
                 rotations and shreds are recorded in the storage cluster's audit log (I-A7)"
                    .into(),
            ));
        }
        let grpc_addr = get("KISEKI_KEYSERVER_GRPC_ADDR")
            .unwrap_or_else(|| DEFAULT_GRPC_ADDR.into())
            .parse()
            .map_err(|e| KeyserverError::Config(format!("KISEKI_KEYSERVER_GRPC_ADDR: {e}")))?;
        Ok(Self {
            node_id,
            peers,
            grpc_addr,
            data_dir: required(get, "KISEKI_DATA_DIR")?.into(),
            ca_path: required(get, "KISEKI_CA_PATH")?.into(),
            cert_path: required(get, "KISEKI_CERT_PATH")?.into(),
            key_path: required(get, "KISEKI_KEY_PATH")?.into(),
            crl_path: get("KISEKI_CRL_PATH")
                .filter(|v| !v.is_empty())
                .map(Into::into),
            spiffe_path: get("KISEKI_SPIFFE_SOCKET")
                .filter(|v| !v.is_empty())
                .map(Into::into),
            shred_window,
            retired_keep,
            profile,
            audit,
        })
    }
}

/// The first certificate in a PEM chain, as DER.
fn rustls_pemfile_first_der(pem: &[u8]) -> Result<Vec<u8>, KeyserverError> {
    let mut reader = std::io::BufReader::new(pem);
    let first = rustls_pemfile::certs(&mut reader)
        .next()
        .ok_or_else(|| KeyserverError::Tls("no certificate in KISEKI_CERT_PATH".into()))?
        // Not the parser's words: they quote the file.
        .map_err(|_| KeyserverError::Tls("KISEKI_CERT_PATH is not valid PEM".into()))?;
    Ok(first.as_ref().to_vec())
}

fn read(path: &PathBuf) -> Result<Vec<u8>, KeyserverError> {
    std::fs::read(path).map_err(|e| KeyserverError::Tls(format!("read {}: {e}", path.display())))
}

type ListenerTask = tokio::task::JoinHandle<std::io::Result<()>>;

/// Start this member of both key groups on one Raft listener (ADR-041
/// multiplexing): the system group and the tenant key group register
/// under their own group ids. A single member has no network.
async fn start_groups(
    config: &KeyserverConfig,
    identity: &dyn crate::node_identity::NodeIdentitySource,
    tls: KeyGroupTls,
) -> Result<(OpenRaftKeyStore, TenantKeyGroup, Option<ListenerTask>), KeyserverError> {
    let multi = config.peers.len() > 1;
    let (registry, raft_listener) = if multi {
        let addr = &config.peers[&config.node_id];
        let server = Some(Arc::clone(&tls.server));
        let listener = kiseki_raft::RaftRpcListener::new(addr.clone(), server)
            .bind()
            .await
            .map_err(|e| KeyserverError::Listen(format!("{addr}: {e}")))?;
        let registry = listener.registry();
        (Some(registry), Some(tokio::spawn(listener.run())))
    } else {
        (None, None)
    };
    let storage = || KeyGroupStorage {
        data_dir: &config.data_dir,
        identity,
    };
    let started = tokio::try_join!(
        OpenRaftKeyStore::start(
            GroupKind::System,
            config.node_id,
            &config.peers,
            Some(storage()),
            Some(tls.clone()),
            registry.clone(),
        ),
        TenantKeyGroup::start(
            config.node_id,
            &config.peers,
            Some(storage()),
            Some(tls),
            registry,
        ),
    );
    match started {
        Ok((store, tenants)) => Ok((store, tenants, raft_listener)),
        Err(e) => {
            if let Some(h) = raft_listener {
                h.abort();
            }
            Err(e.into())
        }
    }
}

/// Where this member records key operations. `from_lookup` has refused a
/// production configuration without an audit address.
fn key_audit(config: &KeyserverConfig) -> Arc<dyn KeyAudit> {
    if let Some(target) = config.audit.clone() {
        return Arc::new(ForwardedKeyAudit::new(target));
    }
    tracing::error!(
        profile = config.profile.name(),
        "keyserver: KISEKI_KEYSERVER_AUDIT_ADDRS is unset; key rotations and shreds go to \
         the process log only, not the audit log"
    );
    Arc::new(LogOnlyKeyAudit)
}

/// The TLS of the key groups, and that of the listener for everybody else.
fn tls_of(
    ca: &[u8],
    cert: &[u8],
    key: &[u8],
    crl: Option<&[u8]>,
) -> Result<(KeyGroupTls, rustls::ServerConfig), KeyserverError> {
    // Key-group Raft: keyserver certificates on both ends (ADR-007
    // amendment). A storage node cannot speak the group's Raft, and a
    // leader never replicates keys to a peer that is not a keyserver.
    let own_cert = rustls_pemfile_first_der(cert)?;
    if cluster_role_id(&own_cert, ROLE_KEYSERVER).is_none() {
        return Err(KeyserverError::Tls(
            "this member's certificate does not carry spiffe://cluster/keyserver/<id>".into(),
        ));
    }
    let client = TlsConfig::client_config_requiring_server_role(ca, cert, key, ROLE_KEYSERVER)
        .map_err(|e| KeyserverError::Tls(e.to_string()))?;
    let server = TlsConfig::server_config_requiring_client_role(ca, cert, key, crl, ROLE_KEYSERVER)
        .map_err(|e| KeyserverError::Tls(e.to_string()))?;
    // The gRPC listener checks the same CRL (I-Auth1, GH #339). tonic's
    // `ServerTlsConfig` takes no CRL, so until now `KISEKI_CRL_PATH`
    // reached the key-group Raft listener but not this one, which hands
    // out tenant KEKs.
    let grpc_server = TlsConfig::server_config_with_crl(ca, cert, key, crl)
        .map_err(|e| KeyserverError::Tls(e.to_string()))?;
    let group = KeyGroupTls {
        client: Arc::new(client),
        server: Arc::new(server),
    };
    Ok((group, grpc_server))
}

/// Start this member, wait until it holds the group's current epoch,
/// then serve `KeyManagerService` over mTLS until `shutdown` resolves.
///
/// # Errors
/// Any [`KeyserverError`]; the process should exit non-zero.
pub async fn run(
    config: KeyserverConfig,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<(), KeyserverError> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    // Buffers on the way, of the network and the decoder, are in no locked memory.
    let dumps = kiseki_crypto::keys::disable_core_dumps();
    let dumps = dumps.map_err(|e| e.to_string());
    kiseki_common::profile::core_dump_verdict(config.profile, dumps)
        .map_err(KeyserverError::Config)?;
    let module = kiseki_crypto::approved::module(kiseki_transport::config::tls_is_fips());
    if let Some(module) = module.map_err(KeyserverError::Config)? {
        tracing::info!(module, "FIPS build");
    }
    let ca = read(&config.ca_path)?;
    let cert = read(&config.cert_path)?;
    let key = read(&config.key_path)?;
    let crl = config.crl_path.as_ref().map(read).transpose()?;

    let (tls, grpc_server) = tls_of(&ca, &cert, &key, crl.as_deref())?;

    std::fs::create_dir_all(&config.data_dir)
        .map_err(|e| KeyserverError::Config(format!("KISEKI_DATA_DIR: {e}")))?;
    let identity = select_node_identity(&NodeIdentityInputs {
        spiffe_path: config.spiffe_path.as_deref(),
        mtls_key_path: Some(&config.key_path),
        data_dir: Some(&config.data_dir),
    })
    .ok_or(KeyserverError::NoIdentity)?;

    // D26c-i: the keyserver holds every master key; under production it
    // does not run with key memory it cannot lock.
    kiseki_common::profile::key_memory_lock_verdict(
        config.profile,
        kiseki_crypto::keys::key_memory_lockable(),
    )
    .map_err(KeyserverError::Config)?;
    tracing::info!(
        node_id = config.node_id,
        members = config.peers.len().max(1),
        profile = config.profile.name(),
        "keyserver: joining the key group"
    );
    if config.shred_window < crate::tenant_grpc::DEFAULT_SHRED_WINDOW {
        tracing::warn!(
            window_secs = config.shred_window.as_secs(),
            "keyserver: the break-glass shred objection window is shorter than D26a's 24 h"
        );
    }
    let (store, tenants, raft_listener) = start_groups(&config, identity.as_ref(), tls).await?;
    // D26c-ii: the profile is per key group; a member whose own differs
    // from the recorded one does not serve.
    if let Err(e) = store.agree_group_profile(config.profile).await {
        if let Some(h) = raft_listener {
            h.abort();
        }
        return Err(KeyserverError::Config(e));
    }
    let store = Arc::new(store);
    let tenants = Arc::new(tenants);
    tracing::info!(grpc = %config.grpc_addr, "keyserver: holding the current epoch; serving");

    let grpc_listener = tokio::net::TcpListener::bind(config.grpc_addr)
        .await
        .map_err(|e| KeyserverError::Serve(format!("bind {}: {e}", config.grpc_addr)))?;
    let audit = key_audit(&config);
    let onlookers = tells_of_onlookers(Arc::clone(&audit), config.profile);
    let retention = crate::retention::asks(config.audit.clone());
    // Only under the test and dev profiles the quiet days can be fewer, and then so is this.
    let knows_after = destruction::KNOWS_AFTER.min(config.retired_keep);
    let askers = destruction::Askers::new(knows_after);
    let nodes = destruction::nodes_of(config.audit.clone());
    let serving = Server::builder()
        .add_service(KeyManagerServiceServer::new(
            KeyManagerGrpc::delivering(Arc::clone(&store), Arc::clone(&audit))
                .with_profile(config.profile.name())
                .with_retired_keep(config.retired_keep)
                .with_storage(nodes, askers),
        ))
        .add_service(TenantKeyStoreServiceServer::new(
            TenantKeyStoreGrpc::new(Arc::clone(&tenants), audit, retention)
                .with_shred_window(config.shred_window),
        ))
        .serve_with_incoming_shutdown(
            kiseki_transport::grpc_tls::incoming(
                grpc_listener,
                &Arc::new(grpc_server),
                "keyserver",
            ),
            shutdown,
        );
    // A member whose group has stopped destroys nothing any more, and would answer from its last
    // state. Started again, it reads the entry again.
    let result = tokio::select! {
        served = serving => served.map_err(|e| KeyserverError::Serve(e.to_string())),
        why = store.has_ended() => Err(KeyserverError::Ended("system", why)),
        why = tenants.has_ended() => Err(KeyserverError::Ended("tenant", why)),
        never = tells_of_its_votes(&store, &tenants) => match never {},
        never = onlookers => match never {},
    };

    if let Some(h) = raft_listener {
        h.abort();
    }
    if let Ok(store) = Arc::try_unwrap(store) {
        store.shutdown().await;
    }
    if let Ok(tenants) = Arc::try_unwrap(tenants) {
        tenants.shutdown().await;
    }
    result
}

/// I-O7, ADR-018: says in the log and in the cluster's audit log when somebody may get at the keys
/// in this process's memory. It goes on serving. Under the `dev` profile a debugger is welcome.
async fn tells_of_onlookers(
    audit: Arc<dyn KeyAudit>,
    profile: Profile,
) -> std::convert::Infallible {
    let (seen, looks) = tokio::sync::mpsc::unbounded_channel();
    if profile != Profile::Dev {
        if let Err(e) = watch(move |now, there| seen.send((now, there)).is_ok()) {
            tracing::error!(error = %e, "keyserver: nobody watches who reads its memory (I-O7)");
        }
    }
    tells_of(looks, audit.as_ref()).await;
    // Nobody watches: a debugger is welcome, or there is no thread for it.
    std::future::pending().await
}

/// Until there are no more `looks`.
async fn tells_of(
    mut looks: tokio::sync::mpsc::UnboundedReceiver<(Instant, BTreeSet<Sign>)>,
    audit: &dyn KeyAudit,
) {
    let (mut told, mut owed) = (Told::default(), std::collections::BTreeMap::new());
    while let Some((now, there)) = looks.recv().await {
        for sign in told.news(now, &there) {
            tracing::error!(sign = sign.label(), "keyserver: {} (I-O7)", sign.text());
            owed.insert(sign, now_ms());
        }
        // What cannot be recorded now is tried again at the next look.
        while let Some((sign, at_ms)) = owed.first_key_value().map(|(s, at)| (*s, *at)) {
            let record = KeyRecord {
                at_ms,
                kind: KeyEventKind::Exposed,
                tenant: None,
                actor: "keyserver".into(),
                description: kiseki_audit::audit_text!["a keyserver: ", sign.text(), " (I-O7)"],
            };
            if let Err(e) = audit.commit(&record).await {
                tracing::error!(error = %e, "keyserver: I-O7: not in the audit log yet");
                break;
            }
            owed.remove(&sign);
        }
    }
}

/// Logs whenever it changes whether this member counts for what the groups commit. One whose data
/// directory was emptied does not for a while, and if another one is emptied meanwhile the groups
/// are closed for good.
async fn tells_of_its_votes(
    system: &OpenRaftKeyStore,
    tenants: &TenantKeyGroup,
) -> std::convert::Infallible {
    let mut told = None;
    loop {
        let has = (system.is_voter(), tenants.is_voter());
        if told.replace(has) != Some(has) {
            if has == (true, true) {
                tracing::info!("keyserver: this member has a vote in both key groups");
            } else {
                tracing::warn!(
                    system = has.0,
                    tenant = has.1,
                    "keyserver: this member has no vote in a key group. Do not stop or empty \
                     another keyserver until it has"
                );
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| m.get(k).cloned()
    }

    const BASE: &[(&str, &str)] = &[
        ("KISEKI_KEYSERVER_NODE_ID", "2"),
        ("KISEKI_DATA_DIR", "/var/lib/kiseki-keyserver"),
        ("KISEKI_CA_PATH", "/etc/kiseki/ca.pem"),
        ("KISEKI_CERT_PATH", "/etc/kiseki/ks.pem"),
        ("KISEKI_KEY_PATH", "/etc/kiseki/ks.key"),
    ];

    /// Refuses the first record.
    #[derive(Default)]
    struct Recorder {
        asked: std::sync::atomic::AtomicU32,
        kept: std::sync::Mutex<Vec<KeyRecord>>,
    }

    #[tonic::async_trait]
    impl KeyAudit for Recorder {
        async fn commit(&self, record: &KeyRecord) -> Result<(), String> {
            let before = self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if before == 0 {
                return Err("no quorum".into());
            }
            self.kept.lock().unwrap().push(record.clone());
            Ok(())
        }
    }

    /// I-O7: who may have read the keys is on record, with the time at which it was seen, also if
    /// the audit log did not take it at first and the sign is gone by then.
    #[tokio::test]
    async fn a_sign_of_an_onlooker_is_recorded_once() {
        let (seen, looks) = tokio::sync::mpsc::unbounded_channel();
        let held = BTreeSet::from([Sign::StoodStill]);
        for there in [held.clone(), BTreeSet::new(), held, BTreeSet::new()] {
            seen.send((Instant::now(), there)).unwrap();
        }
        drop(seen);
        let (audit, before) = (Recorder::default(), now_ms());
        tells_of(looks, &audit).await;
        let kept = audit.kept.lock().unwrap();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(kept[0].kind, KeyEventKind::Exposed);
        assert!(kept[0].at_ms >= before && kept[0].at_ms <= now_ms());
        let said = kept[0].description.as_str();
        assert!(
            said.starts_with("a keyserver: the process did not run"),
            "{said}"
        );
    }

    #[test]
    fn parses_a_three_member_config() {
        let mut env = BASE.to_vec();
        env.push((
            "KISEKI_KEYSERVER_PEERS",
            "1=10.0.0.1:9401, 2=10.0.0.2:9401,3=10.0.0.3:9401",
        ));
        env.push(("KISEKI_KEYSERVER_AUDIT_ADDRS", "n1.example:9100"));
        let c = KeyserverConfig::from_lookup(&lookup(&env)).unwrap();
        assert_eq!(c.node_id, 2);
        assert_eq!(c.peers.len(), 3);
        assert_eq!(c.peers[&2], "10.0.0.2:9401");
        assert_eq!(c.grpc_addr, DEFAULT_GRPC_ADDR.parse().unwrap());
    }

    /// ADR-057 §3 (I-A7): no audit log, no production keyserver.
    #[test]
    fn production_needs_an_audit_address_and_test_does_not() {
        let with = |extra: &[(&str, &str)]| {
            let mut env = BASE.to_vec();
            env.extend_from_slice(extra);
            KeyserverConfig::from_lookup(&lookup(&env))
        };
        for profile in [&[][..], &[("KISEKI_PROFILE", "production")]] {
            let err = with(profile).unwrap_err().to_string();
            assert!(err.contains("KISEKI_KEYSERVER_AUDIT_ADDRS"), "{err}");
        }
        assert!(with(&[("KISEKI_PROFILE", "test")]).unwrap().audit.is_none());

        let addrs = (
            "KISEKI_KEYSERVER_AUDIT_ADDRS",
            "n1.example:9100, n2.example:9100",
        );
        let audit = with(&[addrs]).unwrap().audit.unwrap();
        assert_eq!(audit.addrs, ["n1.example:9100", "n2.example:9100"]);
        assert_eq!(audit.cert_path, PathBuf::from("/etc/kiseki/ks.pem"));

        for bad in ["n1.example", "n1.example:x", "n1 example:9100"] {
            assert!(
                with(&[("KISEKI_KEYSERVER_AUDIT_ADDRS", bad)]).is_err(),
                "accepted {bad:?}"
            );
        }
        let ca = (
            "KISEKI_KEYSERVER_AUDIT_CA_PATH",
            "/etc/kiseki/storage-ca.pem",
        );
        assert!(with(&[addrs, ca]).is_err(), "accepted one path of three");
        let audit = with(&[
            addrs,
            ca,
            ("KISEKI_KEYSERVER_AUDIT_CERT_PATH", "/a.pem"),
            ("KISEKI_KEYSERVER_AUDIT_KEY_PATH", "/a.key"),
        ])
        .unwrap()
        .audit
        .unwrap();
        assert_eq!(audit.ca_path, PathBuf::from(ca.1));
    }

    #[test]
    fn a_retired_key_is_kept_for_a_week_unless_somebody_says_otherwise() {
        let keep = |profile, days| {
            let mut env = BASE.to_vec();
            env.push(("KISEKI_KEYSERVER_AUDIT_ADDRS", "n1.example:9100"));
            env.push(("KISEKI_PROFILE", profile));
            env.push(("KISEKI_KEYSERVER_RETIRED_KEEP_DAYS", days));
            let config = KeyserverConfig::from_lookup(&lookup(&env));
            let keep = config.map(|c| c.retired_keep.as_secs() / 86_400);
            keep.map_err(|e| e.to_string())
        };
        assert_eq!(keep("production", ""), Ok(7));
        assert_eq!(keep("production", "3"), Ok(3));
        assert!(keep("production", "2").unwrap_err().contains("at least 3"));
        assert_eq!(keep("test", "0"), Ok(0));
        assert!(keep("test", "-1").is_err());
    }

    #[test]
    fn refuses_missing_tls_material_and_bad_peers() {
        type Env = Vec<(&'static str, &'static str)>;
        // A start that is refused for another reason would say nothing here.
        let refused = |change: &dyn Fn(&mut Env), names: &str| {
            let mut env = BASE.to_vec();
            env.push(("KISEKI_KEYSERVER_AUDIT_ADDRS", "n1.example:9100"));
            change(&mut env);
            let config = KeyserverConfig::from_lookup(&lookup(&env));
            let err = config.expect_err("started").to_string();
            assert!(err.contains(names), "{err}, not {names}");
        };
        for name in [
            "KISEKI_CA_PATH",
            "KISEKI_CERT_PATH",
            "KISEKI_KEY_PATH",
            "KISEKI_DATA_DIR",
        ] {
            refused(&|env| env.retain(|(k, _)| *k != name), name);
        }
        for (peers, why) in [
            ("1=a:1,3=c:3", "does not list this member"),
            ("1=a:1,1=b:2", "twice"),
            ("1=a:1,2=a:1", "same address"),
            ("x=a:1", "not a number"),
            ("1:a", "not id=host:port"),
        ] {
            refused(&|env| env.push(("KISEKI_KEYSERVER_PEERS", peers)), why);
        }
        let zero = ("KISEKI_KEYSERVER_NODE_ID", "0");
        refused(&|env| env[0] = zero, zero.0);
    }
}
