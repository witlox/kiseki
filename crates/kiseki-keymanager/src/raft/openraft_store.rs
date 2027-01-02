//! OpenRaft-backed key store.
//!
//! Wraps a `Raft<KeyTypeConfig>` handle for consensus-replicated
//! key management. Reads from shared state machine inner, writes
//! go through `client_write()`.

use std::collections::BTreeMap;
use std::sync::Arc;

use kiseki_common::ids::ShardId;
use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_raft::{
    tcp_transport, DiskId, FjallRaftLogStore, KisekiRaftConfig, MemLogStore, StubNetworkFactory,
    TcpNetworkFactory,
};
use openraft::storage::{RaftLogReader as _, RaftLogStorage as _};
use openraft::type_config::async_runtime::WatchReceiver;
use openraft::{EntryPayload, Raft};
use uuid::Uuid;

/// Constant `ShardId` for the key-manager Raft group. The group is
/// cluster-wide (one per cluster, not per log shard) but the
/// multiplexed Raft transport (ADR-041) requires every Raft group to
/// register under a `ShardId`. Pick a deterministic UUID derived
/// from the literal "kiseki-keymanager" so client and server agree
/// without configuration.
pub const KEYMANAGER_RAFT_GROUP_ID: ShardId = ShardId(Uuid::from_u128(
    0x6b65_794d_676d_725f_5261_6674_4772_6f70_u128, // "keyMgmr_RaftGrop" ASCII
));

/// `ShardId` of the tenant key group (GH #332, ADR-028 §6): a second
/// group in the keyserver, multiplexed on the same Raft port.
pub const TENANT_KEY_RAFT_GROUP_ID: ShardId = ShardId(Uuid::from_u128(
    0x7465_6e61_6e74_4b65_7947_726f_7570_7631_u128, // "tenantKeyGroupv1" ASCII
));

/// Which of the keyserver's two Raft groups a store is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GroupKind {
    /// System master keys (ADR-007).
    System,
    /// Internal-mode tenant KEKs and tenant roots (ADR-028 §6).
    Tenant,
}

impl GroupKind {
    fn group_id(self) -> ShardId {
        match self {
            Self::System => KEYMANAGER_RAFT_GROUP_ID,
            Self::Tenant => TENANT_KEY_RAFT_GROUP_ID,
        }
    }

    fn log_dir(self) -> &'static str {
        match self {
            Self::System => "keymanager",
            Self::Tenant => "tenantkeys",
        }
    }

    fn seal_domain(self) -> &'static [u8] {
        match self {
            Self::System => super::at_rest::SALT_DOMAIN,
            Self::Tenant => super::at_rest::TENANT_SALT_DOMAIN,
        }
    }
}

use zeroize::Zeroizing;

use super::at_rest::KeyLogSealer;
use super::slots;
use super::state_machine::{KeyStateMachine, StateMachineInner};
use super::types::KeyTypeConfig;
use crate::epoch::{EpochInfo, KeyManagerOps};
use crate::error::KeyManagerError;
use crate::health::{KeyManagerHealth, KeyManagerStatus};
use crate::node_identity::NodeIdentitySource;
use crate::raft_store::KeyCommand;
use crate::retirement::{Quiet, Retirement};

type C = KeyTypeConfig;

/// Where a key group member keeps its Raft log, and the node identity
/// its at-rest sealing key is derived from. There is no persistent mode
/// without an identity: the log carries master keys and is never
/// written unsealed (GH #109, ADR-007).
pub struct KeyGroupStorage<'a> {
    /// Data directory; the log lives under `raft/keymanager` (system
    /// group) or `raft/tenantkeys` (tenant group).
    pub data_dir: &'a std::path::Path,
    /// Node identity the sealing key is derived from.
    pub identity: &'a dyn NodeIdentitySource,
}

/// mTLS for the key group's Raft traffic: the client side for calls to
/// peers and the server side for this member's listener. Both must
/// verify the peer against the cluster CA (`kiseki_transport`'s
/// `TlsConfig::client_config` / `server_config` build them that way).
/// A multi-member group refuses to start without it: Raft replicates
/// master keys, so there is no plaintext mode (GH #109).
#[derive(Clone)]
pub struct KeyGroupTls {
    /// Outbound: presents this member's certificate, verifies peers.
    pub client: Arc<rustls::ClientConfig>,
    /// Inbound: requires and verifies a client certificate.
    pub server: Arc<rustls::ServerConfig>,
}

/// OpenRaft-backed key store: one member of the system key manager's
/// Raft group (ADR-007, I-K12).
///
/// Writes go through `client_write()` and so succeed on the leader
/// only; reads come from the member's applied state.
pub struct OpenRaftKeyStore {
    pub(crate) node_id: u64,
    disk: Option<DiskId>,
    pub(crate) raft: Raft<C, KeyStateMachine>,
    pub(crate) state: Arc<tokio::sync::Mutex<StateMachineInner>>,
    /// The member's Raft listener (multi-member groups only); aborted on
    /// drop so a stopped member stops answering its peers.
    listener: Option<tokio::task::JoinHandle<Result<(), std::io::Error>>>,
}

impl Drop for OpenRaftKeyStore {
    fn drop(&mut self) {
        if let Some(h) = self.listener.take() {
            h.abort();
        }
    }
}

/// Raft config for the key group. Identical to the shared default except
/// that the group **never snapshots**: its state machine is in memory,
/// so a snapshot followed by a log purge would leave a restarted member
/// with no record of the purged epochs (I-K21: an epoch any object still
/// needs must stay durable). The log grows by one entry per rotation, so
/// keeping all of it costs nothing.
fn tls_network(
    tls: Option<&KeyGroupTls>,
    group: ShardId,
) -> Result<TcpNetworkFactory<C>, KeyManagerError> {
    let tls = tls.ok_or(KeyManagerError::Misconfigured(
        "a multi-member key group requires mTLS",
    ))?;
    Ok(TcpNetworkFactory::<C>::with_tls(
        group,
        Arc::clone(&tls.client),
    ))
}

fn key_group_config() -> Arc<openraft::Config> {
    let mut config = (*KisekiRaftConfig::default_config()).clone();
    config.snapshot_policy = openraft::SnapshotPolicy::Never;
    Arc::new(config)
}

type ListenerTask = tokio::task::JoinHandle<Result<(), std::io::Error>>;

/// Make a multi-member group reachable: register on the shared listener
/// if there is one, else open this group's own. A single member (no TLS)
/// has no network.
async fn listen(
    raft: &Raft<C, KeyStateMachine>,
    group: ShardId,
    disk: Option<DiskId>,
    tls: Option<&KeyGroupTls>,
    registry: Option<kiseki_raft::RegistryHandle>,
    own_addr: Option<&String>,
) -> std::io::Result<Option<ListenerTask>> {
    let Some(tls) = tls else {
        return Ok(None);
    };
    let keep_on = |registry: &kiseki_raft::RegistryHandle| {
        if let Some(disk) = disk {
            registry.keep_on(disk);
        }
    };
    if let Some(registry) = registry {
        keep_on(&registry);
        registry.register_shard(group, Arc::new(raft.clone()));
        return Ok(None);
    }
    let Some(addr) = own_addr else {
        return Ok(None);
    };
    let server = Some(Arc::clone(&tls.server));
    let listener = tcp_transport::RaftRpcListener::new(addr.clone(), server);
    keep_on(&listener.registry());
    listener
        .registry()
        .register_shard(group, Arc::new(raft.clone()));
    let listener = listener.bind().await?;
    Ok(Some(tokio::spawn(listener.run())))
}

/// Why a member does not start. Who starts it is told only that it did not.
fn not_started(node_id: u64, what: &str, e: &dyn std::fmt::Display) -> KeyManagerError {
    tracing::error!(node_id, error = %e, "key group: cannot open {what}");
    KeyManagerError::Unavailable
}

/// Who votes in the group. A group of more than one needs TLS, and has this member in it.
fn voters_of(
    node_id: u64,
    peers: &BTreeMap<u64, String>,
    has_tls: bool,
) -> Result<BTreeMap<u64, String>, KeyManagerError> {
    if peers.len() < 2 {
        let addr = peers.get(&node_id).map_or("localhost:9102", String::as_str);
        return Ok([(node_id, addr.to_owned())].into());
    }
    if !has_tls {
        return Err(KeyManagerError::Misconfigured(
            "a multi-member key group requires mTLS",
        ));
    }
    if !peers.contains_key(&node_id) {
        return Err(KeyManagerError::Misconfigured(
            "this member is missing from the key group's peers",
        ));
    }
    Ok(peers.clone())
}

/// What seals the log of this member, and has the slots beside it.
fn sealer_of(
    kind: GroupKind,
    (node_id, is_alone): (u64, bool),
    of: &KeyGroupStorage<'_>,
) -> Result<KeyLogSealer, KeyManagerError> {
    let raft = of.data_dir.join("raft");
    let slots = raft.join(format!("{}.slots", kind.log_dir()));
    if raft.join(kind.log_dir()).exists() && !slots.exists() {
        return Err(KeyManagerError::Misconfigured(if is_alone {
            "the log of the key group has no key slots beside it: it is from an older version, \
             or a copy without them. Nothing was changed: the older version can still be started. \
             DO NOT empty the data directory: no other member has these keys, and without them \
             nobody can read the data"
        } else {
            "the log of the key group has no key slots beside it: it is from an older version, \
             or a copy without them. Nothing was changed: the older version can still be started. \
             Only while most of the other members run: empty this member's data directory, and \
             they take it in again. Never do that to two members at once. Wait until this one \
             logs that it has a vote in both key groups"
        }));
    }
    let sealer = KeyLogSealer::for_node_in(of.identity, node_id, kind.seal_domain(), &slots);
    let sealer = sealer.map_err(|e| not_started(node_id, "its key slots", &e))?;
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    if let Some(kind) = slots::keeps_old_blocks(&slots, &mounts) {
        tracing::warn!(
            node_id,
            file_system = kind,
            dir = %slots.display(),
            "key group: this file system does not write in place. A key that is destroyed stays \
             on the disk until the block is used again. Use ext4 or XFS"
        );
    }
    Ok(sealer)
}

/// Before the member joins its group: what it was destroying when it ended is destroyed, and its
/// disk has all other secrets that its log needs.
async fn read_once(log: &mut FjallRaftLogStore<C>, slots: &slots::Slots) -> std::io::Result<()> {
    const AT_ONCE: usize = 256;
    let committed = log.read_committed().await?.map(|id| id.index());
    let end = log.get_log_state().await?.last_log_id;
    let end = end.map_or(0, |id| id.index() + 1);
    let mut state = StateMachineInner::new();
    for from in (0..end).step_by(AT_ONCE) {
        let to = end.min(from + AT_ONCE as u64);
        for entry in log.try_get_log_entries(from..to).await? {
            let is_committed = committed.is_some_and(|last| entry.log_id.index() <= last);
            if let (true, EntryPayload::Normal(command)) = (is_committed, &entry.payload) {
                state.apply_command(command);
            }
        }
    }
    slots.has_read(&state.to_erase)
}

/// The group's core has ended: nothing will come of waiting for it.
fn still_runs(raft: &Raft<C, KeyStateMachine>) -> Result<(), KeyManagerError> {
    let metrics = raft.metrics();
    let state = metrics.borrow_watched().running_state.clone();
    state.map_err(|e| {
        tracing::error!(error = %e, "key group: it has stopped");
        KeyManagerError::Unavailable
    })
}

impl OpenRaftKeyStore {
    /// Start this member of the key group and return once it holds the
    /// group's current epoch.
    ///
    /// - `peers` empty (or only this node): a single-member group on a
    ///   stub network.
    /// - Otherwise every member, this one included, is listed with its
    ///   Raft address. This member listens on its own address, the
    ///   lowest id initializes the group on first start, and the leader
    ///   creates epoch 1 if the group has none.
    /// - `storage` `None` keeps the log in memory; `Some` keeps it on
    ///   disk, sealed with a key derived from the node identity.
    /// - `tls` is required for a multi-member group and unused for a
    ///   single member, which has no network.
    ///
    /// Waits as long as the group takes to form: bound it with a
    /// timeout at the call site.
    ///
    /// # Errors
    /// `Misconfigured` if this member is missing from a multi-member
    /// `peers` or a multi-member group has no `tls`; `Unavailable` if
    /// its log cannot be opened, its address cannot be listened on or
    /// Raft refuses to start.
    pub async fn new(
        node_id: u64,
        peers: &BTreeMap<u64, String>,
        storage: Option<KeyGroupStorage<'_>>,
        tls: Option<KeyGroupTls>,
    ) -> Result<Self, KeyManagerError> {
        Self::start(GroupKind::System, node_id, peers, storage, tls, None).await
    }

    /// Start a member of either group. With `registry`, a multi-member
    /// group registers on that shared Raft listener (the keyserver runs
    /// both groups on one port) instead of opening its own.
    pub(crate) async fn start(
        kind: GroupKind,
        node_id: u64,
        peers: &BTreeMap<u64, String>,
        storage: Option<KeyGroupStorage<'_>>,
        tls: Option<KeyGroupTls>,
        registry: Option<kiseki_raft::RegistryHandle>,
    ) -> Result<Self, KeyManagerError> {
        let group = kind.group_id();
        let config = key_group_config();
        let state_inner = Arc::new(tokio::sync::Mutex::new(StateMachineInner::new()));
        let sealer = storage
            .as_ref()
            .map(|of| sealer_of(kind, (node_id, peers.len() < 2), of));
        let sealer = sealer.transpose()?;
        let slots = sealer.as_ref().map(KeyLogSealer::slots);
        let state_machine = KeyStateMachine::new(Arc::clone(&state_inner), slots);
        let multi = peers.len() > 1;

        let voters = voters_of(node_id, peers, tls.is_some())?;
        let tls = tls.filter(|_| multi);
        let disk = storage.as_ref().map(|s| DiskId::of(s.data_dir)).transpose();
        let disk = disk.map_err(|e| {
            tracing::error!(node_id, error = %e, "key group: the id of this disk");
            KeyManagerError::Unavailable
        })?;
        let raft_dir = storage.as_ref().map(|s| s.data_dir.join("raft"));

        let raft = if let Some((sealer, dir)) = sealer.zip(raft_dir.as_ref()) {
            let slots = sealer.slots();
            let mut log_store =
                FjallRaftLogStore::<C>::open_sealed(&dir.join(kind.log_dir()), Arc::new(sealer))
                    .map_err(|e| not_started(node_id, "its log", &e))?;
            let read = read_once(&mut log_store, &slots).await;
            read.map_err(|e| {
                let help = if multi {
                    "Only while most of the other members run: replace the disk, or empty the data \
                     directory, and they take this one in again"
                } else {
                    "No other member has these keys. Restore a backup of the data directory"
                };
                not_started(node_id, "a key", &format!("{e}. {help}"))
            })?;
            if multi {
                let network = tls_network(tls.as_ref(), group)?;
                kiseki_raft::open((node_id, disk), config, network, log_store, state_machine).await
            } else {
                let network = StubNetworkFactory::<C>::new();
                kiseki_raft::open((node_id, disk), config, network, log_store, state_machine).await
            }
        } else {
            let log_store = MemLogStore::<C>::new();
            if multi {
                let network = tls_network(tls.as_ref(), group)?;
                kiseki_raft::open((node_id, disk), config, network, log_store, state_machine).await
            } else {
                let network = StubNetworkFactory::<C>::new();
                kiseki_raft::open((node_id, disk), config, network, log_store, state_machine).await
            }
        }
        .map_err(|e| not_started(node_id, "its Raft group", &e))?;
        // A member that no other can reach would wait for its group for ever.
        let listener = listen(
            &raft,
            group,
            disk,
            tls.as_ref(),
            registry,
            peers.get(&node_id),
        )
        .await
        .map_err(|e| {
            tracing::error!(node_id, error = %e, "key group: cannot listen for Raft");
            KeyManagerError::Unavailable
        })?;

        // One member begins the group, and only once the others have said that
        // they do not have it: a second group would make keys of its own.
        let tended = kiseki_raft::Tended {
            group,
            node: node_id,
            disk,
            begins: voters.keys().next() == Some(&node_id),
            voters,
            seats: raft_dir.map(|dir| dir.join(format!("{}.voters", kind.log_dir()))),
            tls: tls.map(|tls| tls.client),
            // A keyserver is no node of the cluster.
            left: kiseki_raft::Left::default(),
        };
        tended.start(raft.clone()).await.map_err(|e| {
            tracing::error!(node_id, error = %e, "key group: not begun");
            KeyManagerError::Unavailable
        })?;

        let store = Self {
            node_id,
            disk,
            raft,
            state: state_inner,
            listener,
        };
        match kind {
            GroupKind::System => store.await_current_epoch().await?,
            GroupKind::Tenant => store.await_leader().await?,
        }
        Ok(store)
    }

    /// Whether this member counts for what the group commits. One that lost
    /// its disk does not until it has all of the group's keys again. Nor does
    /// it while the change that makes it a voter is half made: until then a
    /// majority of the voters before it is needed as well.
    #[must_use]
    pub fn is_voter(&self) -> bool {
        let membership = self
            .raft
            .metrics()
            .borrow_watched()
            .membership_config
            .clone();
        kiseki_raft::votes(membership.membership(), self.node_id, self.disk)
    }

    /// Wait until the group has elected a leader (the tenant group has
    /// no epoch to bootstrap).
    async fn await_leader(&self) -> Result<(), KeyManagerError> {
        while self.raft.current_leader().await.is_none() {
            still_runs(&self.raft)?;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        Ok(())
    }

    /// Wait until this member holds a current epoch. The leader creates
    /// epoch 1 if, after a linearizable read (so every committed entry
    /// is applied), the group still has none; followers wait for it to
    /// replicate.
    async fn await_current_epoch(&self) -> Result<(), KeyManagerError> {
        loop {
            if self.state.lock().await.epochs.iter().any(|e| e.is_current) {
                return Ok(());
            }
            still_runs(&self.raft)?;
            let leader = self.raft.current_leader().await;
            if leader == Some(self.node_id)
                && self
                    .raft
                    .ensure_linearizable(openraft::ReadPolicy::ReadIndex)
                    .await
                    .is_ok()
                && self.state.lock().await.epochs.is_empty()
            {
                let mut key_material = Zeroizing::new([0u8; 32]);
                aws_lc_rs::rand::fill(&mut *key_material)
                    .map_err(|_| KeyManagerError::KeyGenerationFailed)?;
                // A lost leadership between the check and the write
                // surfaces as an error; the loop retries. CreateEpoch is
                // idempotent per epoch, so a duplicate is a no-op.
                if self
                    .raft
                    .client_write(KeyCommand::CreateEpoch {
                        epoch: 1,
                        key_material: key_material.to_vec(),
                    })
                    .await
                    .is_ok()
                {
                    let _ = self
                        .raft
                        .client_write(KeyCommand::MarkMigrationComplete { epoch: 1 })
                        .await;
                }
                continue;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// D26c-ii: agree the key group's deployment profile. The leader
    /// records `own` if, after a linearizable read, none is recorded;
    /// every member then compares. A member whose profile differs from
    /// the group's is refused (the profile is per cluster, owner decision
    /// 2026-12-19).
    ///
    /// # Errors
    /// The recorded profile is not `own`.
    pub async fn agree_group_profile(
        &self,
        own: kiseki_common::profile::Profile,
    ) -> Result<(), String> {
        loop {
            let recorded = self.state.lock().await.profile.clone();
            match recorded {
                Some(p) if p == own.name() => return Ok(()),
                Some(p) => {
                    return Err(format!(
                        "this keyserver runs KISEKI_PROFILE={} but its key group's profile is \
                         {p}; a member may not run a different profile from its group (D26c-ii)",
                        own.name()
                    ))
                }
                None => {}
            }
            if self.raft.current_leader().await == Some(self.node_id)
                && self
                    .raft
                    .ensure_linearizable(openraft::ReadPolicy::ReadIndex)
                    .await
                    .is_ok()
                && self.state.lock().await.profile.is_none()
            {
                let _ = self
                    .raft
                    .client_write(KeyCommand::SetGroupProfile {
                        profile: own.name().to_owned(),
                    })
                    .await;
                continue;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// Whether this member currently believes it leads the group.
    /// Writes (`rotate`, `mark_migration_complete`) succeed only there.
    pub async fn is_leader(&self) -> bool {
        self.raft.current_leader().await == Some(self.node_id)
    }

    /// This member as it would be if another led the group: the leader's
    /// id is no longer its own.
    #[cfg(test)]
    pub(crate) fn led_by_another(mut self) -> Self {
        self.node_id += 1;
        self
    }

    /// Returns when the group's core has ended, and why. Nothing is destroyed here any more, and
    /// what is answered is from the last state.
    pub async fn has_ended(&self) -> String {
        // Taken once: a new one has always changed, and the loop would never sleep.
        let mut metrics = self.raft.metrics();
        loop {
            if let Err(e) = metrics.borrow_watched().running_state.clone() {
                return e.to_string();
            }
            if metrics.changed().await.is_err() {
                return "its core is gone".into();
            }
        }
    }

    /// Stop this member: shut its Raft core down (releasing the log
    /// store) and stop its listener. Dropping the store alone leaves
    /// the Raft core running until the runtime ends.
    pub async fn shutdown(mut self) {
        if let Some(h) = self.listener.take() {
            h.abort();
        }
        let _ = self.raft.shutdown().await;
    }

    /// Get health status.
    pub async fn health(&self) -> KeyManagerHealth {
        let inner = self.state.lock().await;
        let current_epoch = inner
            .epochs
            .iter()
            .find(|e| e.is_current)
            .map(|e| e.epoch.0);
        KeyManagerHealth {
            status: KeyManagerStatus::Healthy,
            epoch_count: inner.epochs.len(),
            current_epoch,
        }
    }
}

impl OpenRaftKeyStore {
    async fn change(&self, cmd: KeyCommand) -> Result<super::types::KeyResponse, KeyManagerError> {
        let answer = self.raft.client_write(cmd).await;
        match answer.map_err(|_| KeyManagerError::Unavailable)?.data {
            super::types::KeyResponse::RetirementRefused(why) => {
                Err(KeyManagerError::RetirementRefused(why))
            }
            answer => Ok(answer),
        }
    }

    async fn change_retirement(&self, cmd: KeyCommand) -> Result<(), KeyManagerError> {
        match self.change(cmd).await? {
            super::types::KeyResponse::Ok => Ok(()),
            other => Err(KeyManagerError::RetirementRefused(other.to_string())),
        }
    }
}

#[tonic::async_trait]
impl KeyManagerOps for OpenRaftKeyStore {
    async fn fetch_master_key(
        &self,
        epoch: KeyEpoch,
    ) -> Result<Arc<SystemMasterKey>, KeyManagerError> {
        let inner = self.state.lock().await;
        if inner.destroyed.is_some_and(|(_, up_to)| epoch.0 <= up_to) {
            return Err(KeyManagerError::EpochDestroyed(epoch));
        }
        inner
            .epochs
            .iter()
            .find(|e| e.epoch == epoch)
            .and_then(|e| e.key.clone())
            .ok_or(KeyManagerError::EpochNotFound(epoch))
    }

    async fn current_epoch(&self) -> Result<KeyEpoch, KeyManagerError> {
        let inner = self.state.lock().await;
        inner
            .epochs
            .iter()
            .find(|e| e.is_current)
            .map(|e| e.epoch)
            .ok_or(KeyManagerError::Unavailable)
    }

    /// Confirmed by a majority, so a leader that has lost its own says no
    /// before anything is recorded or attempted.
    async fn leads(&self) -> bool {
        const LIMIT: std::time::Duration = std::time::Duration::from_secs(5);
        let confirmed = self
            .raft
            .ensure_linearizable(openraft::ReadPolicy::ReadIndex);
        self.is_leader().await && matches!(tokio::time::timeout(LIMIT, confirmed).await, Ok(Ok(_)))
    }

    async fn rotate(&self) -> Result<KeyEpoch, KeyManagerError> {
        // A leader elected a moment ago may not have applied every epoch.
        self.raft
            .ensure_linearizable(openraft::ReadPolicy::ReadIndex)
            .await
            .map_err(|_| KeyManagerError::Unavailable)?;
        let next_epoch = {
            let inner = self.state.lock().await;
            inner.epochs.iter().map(|e| e.epoch.0).max().unwrap_or(0) + 1
        };

        let mut key_material = [0u8; 32];
        aws_lc_rs::rand::fill(&mut key_material)
            .map_err(|_| KeyManagerError::KeyGenerationFailed)?;

        let answer = self
            .raft
            .client_write(KeyCommand::CreateEpoch {
                epoch: next_epoch,
                key_material: key_material.to_vec(),
            })
            .await
            .map_err(|_| KeyManagerError::Unavailable)?;
        match answer.data {
            super::types::KeyResponse::Epoch(epoch) => Ok(KeyEpoch(epoch)),
            // Another rotation took this epoch first.
            _ => Err(KeyManagerError::RotationInProgress),
        }
    }

    async fn mark_migration_complete(&self, epoch: KeyEpoch) -> Result<(), KeyManagerError> {
        {
            let inner = self.state.lock().await;
            if !inner.epochs.iter().any(|e| e.epoch == epoch) {
                return Err(KeyManagerError::EpochNotFound(epoch));
            }
        }

        self.raft
            .client_write(KeyCommand::MarkMigrationComplete { epoch: epoch.0 })
            .await
            .map_err(|_| KeyManagerError::Unavailable)?;

        Ok(())
    }

    async fn list_epochs(&self) -> Vec<EpochInfo> {
        let inner = self.state.lock().await;
        inner
            .epochs
            .iter()
            .map(|e| EpochInfo {
                epoch: e.epoch,
                is_current: e.is_current,
                migration_complete: e.migration_complete,
            })
            .collect()
    }

    async fn retire(&self, wanted: Retirement) -> Result<(), KeyManagerError> {
        self.change_retirement(KeyCommand::RetireEpochs(wanted))
            .await
    }

    async fn cancel_retirement(&self, id: uuid::Uuid) -> Result<(), KeyManagerError> {
        self.change_retirement(KeyCommand::CancelRetirement { id })
            .await
    }

    async fn retirement(&self) -> Option<Retirement> {
        self.state.lock().await.retirement.clone()
    }

    async fn storage_said(
        &self,
        id: uuid::Uuid,
        has_nothing: bool,
        at_ms: u64,
    ) -> Result<(), KeyManagerError> {
        let is_no_news = {
            let state = self.state.lock().await;
            state.quiet.is_none() && state.retirement.as_ref().is_some_and(|r| r.id == id)
        };
        if !has_nothing && is_no_news {
            // The log of this group is kept for ever.
            return Ok(());
        }
        self.change_retirement(KeyCommand::StorageSaid {
            id,
            has_nothing,
            at_ms,
        })
        .await
    }

    async fn destroy_epochs(&self, id: uuid::Uuid, since_ms: u64) -> Result<u64, KeyManagerError> {
        let destroy = KeyCommand::DestroyEpochs { id, since_ms };
        match self.change(destroy).await? {
            super::types::KeyResponse::EpochsDestroyed(up_to) => Ok(up_to),
            other => Err(KeyManagerError::RetirementRefused(other.to_string())),
        }
    }

    async fn destroyed(&self) -> Option<uuid::Uuid> {
        self.state.lock().await.destroyed.map(|(id, _)| id)
    }

    async fn quiet(&self) -> Option<Quiet> {
        self.state.lock().await.quiet
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The nodes can have something for months, and their leader says so each hour. The log of this
    /// group is kept for ever.
    #[tokio::test]
    async fn a_no_after_a_no_is_no_entry() {
        let alone = BTreeMap::new();
        let store = OpenRaftKeyStore::new(1, &alone, None, None).await.unwrap();
        store.rotate().await.unwrap();
        let wanted = Retirement {
            id: Uuid::from_u128(1),
            up_to: 1,
            by: "an admin".into(),
            reason: "each quarter".into(),
            at_ms: 1,
        };
        store.retire(wanted.clone()).await.unwrap();
        let entries = || store.state.lock();
        let before = entries().await.last_applied_log;
        let says = |id, has_nothing| store.storage_said(id, has_nothing, 5);
        for _ in 0..3 {
            says(wanted.id, false).await.unwrap();
        }
        assert_eq!(entries().await.last_applied_log, before);
        // Of another retirement nobody is heard, whatever it is.
        assert!(says(Uuid::from_u128(2), false).await.is_err());

        says(wanted.id, true).await.unwrap();
        assert!(store.quiet().await.is_some());
        says(wanted.id, false).await.unwrap();
        assert_eq!(store.quiet().await, None);
    }

    /// A keyserver whose group has stopped erases nothing any more, and has to end.
    #[tokio::test]
    async fn a_group_that_stops_says_so() {
        let alone = BTreeMap::new();
        let store = OpenRaftKeyStore::new(1, &alone, None, None).await.unwrap();
        // While it runs, who waits sleeps: the keyserver waits for this all its life.
        let limit = std::time::Duration::from_secs(1);
        let (mut waits, mut woken) = (std::pin::pin!(store.has_ended()), 0);
        let counted = std::future::poll_fn(|cx| {
            woken += 1;
            std::future::Future::poll(waits.as_mut(), cx)
        });
        let runs = tokio::time::timeout(limit, counted).await;
        assert!(runs.is_err(), "{runs:?}");
        assert!(woken < 100, "woken {woken} times in a second");
        store.raft.shutdown().await.unwrap();
        let limit = std::time::Duration::from_secs(5);
        let ended = tokio::time::timeout(limit, store.has_ended()).await;
        assert_ne!(ended.unwrap(), "");
    }

    /// A shred behind the place up to which the member knew it committed can still be taken back.
    /// And an entry there needs its slot like any other.
    #[tokio::test]
    async fn only_what_is_committed_is_erased_at_the_start() {
        use openraft::storage::{IOFlushed, RaftLogStorage as _};
        type Entry = <C as openraft::RaftTypeConfig>::Entry;
        let dir = tempfile::tempdir().unwrap();
        let identity = crate::node_identity::TestIdentitySource::new(vec![5; 32]);
        let of = KeyGroupStorage {
            data_dir: dir.path(),
            identity: &identity,
        };
        let open = || {
            let sealer = sealer_of(GroupKind::Tenant, (1, true), &of).unwrap();
            let slots = sealer.slots();
            let path = dir.path().join("raft").join(GroupKind::Tenant.log_dir());
            let log = FjallRaftLogStore::<C>::open_sealed(&path, Arc::new(sealer));
            (log.unwrap(), slots)
        };
        let id = |index| openraft::testing::log_id::<C>(1, 1, index);
        let entry = |index, command| Entry {
            log_id: id(index),
            payload: EntryPayload::Normal(command),
        };
        let create = |tenant| KeyCommand::CreateTenant {
            tenant,
            kek: vec![7; 32],
            wrapped_root: vec![8; 60],
        };
        let [first, second] = [1, 2].map(Uuid::from_u128);
        let owner = slots::Owner::Tenant(first);
        {
            let (mut log, _) = open();
            let shred = KeyCommand::ShredTenant { tenant: first };
            let entries = [entry(1, create(first)), entry(2, shred)];
            log.append(entries, IOFlushed::noop()).await.unwrap();
            log.save_committed(Some(id(1))).await.unwrap();
        }
        {
            let (mut log, slots) = open();
            read_once(&mut log, &slots).await.unwrap();
            assert!(slots.to_open(owner).unwrap().is_some(), "not committed");
            log.save_committed(Some(id(2))).await.unwrap();
        }
        let (mut log, slots) = open();
        read_once(&mut log, &slots).await.unwrap();
        assert!(slots.to_open(owner).unwrap().is_none());

        // The only live slot is that of the second tenant, in an entry that is not committed.
        let last = [entry(3, create(second))];
        log.append(last, IOFlushed::noop()).await.unwrap();
        drop((log, slots));
        let (mut log, slots) = open();
        read_once(&mut log, &slots).await.unwrap();
        drop((log, slots));
        let files = std::fs::read_dir(dir.path().join("raft/tenantkeys.slots")).unwrap();
        for path in files.map(|file| file.unwrap().path()) {
            if std::fs::read(&path).unwrap()[8] == 1 {
                std::fs::remove_file(path).unwrap();
            }
        }
        let (mut log, slots) = open();
        let refused = read_once(&mut log, &slots).await.unwrap_err();
        assert!(
            refused.to_string().contains(&second.to_string()),
            "{refused}"
        );
    }
}
