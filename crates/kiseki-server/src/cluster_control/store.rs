//! `OpenRaftControlStore` — wires the control-plane state machine to
//! an openraft handle on the multiplexed Raft transport (ADR-041).
//!
//! ## Apply-side fan-out (`ApplyHook`)
//!
//! The state machine itself is Raft-agnostic and free of side
//! effects. The apply hook is what makes ADR-033 §4 different from
//! "just persist the map" — every node's apply runs the same hook,
//! which lets a single consensus event drive cluster-wide changes
//! to the per-shard Raft groups (e.g. creating the new shard's
//! group locally on every replica during a split).
//!
//! The hook is a trait the runtime injects at construction time so
//! `kiseki-server::cluster_control` doesn't directly depend on
//! `kiseki-log` — the runtime hands it an adapter that owns an
//! `Arc<RaftShardStore>`.

use std::collections::BTreeMap;
use std::sync::Arc;

use kiseki_common::cluster_nodes::ClusterNodes;
use kiseki_common::ids::{NodeId, OrgId, ShardId};
use kiseki_log::counts::ClosedShard;
use kiseki_raft::{
    FjallRaftLogStore, KisekiRaftConfig, MemLogStore, RegistryHandle, TcpNetworkFactory,
};
use openraft::log_id::RaftLogId;
use openraft::type_config::async_runtime::WatchReceiver;
use openraft::Raft;

use super::commands::ControlCommand;
use super::opener::{Job, ShardOpener};
use super::state_machine::ControlStateMachine;
use super::types::{ControlResponse, ControlTypeConfig};

#[allow(unused_imports)] // re-exported by mod.rs
pub use super::types::CONTROL_RAFT_GROUP_ID;

type C = ControlTypeConfig;

/// Hook invoked on every node when the control-plane state machine
/// applies a topology mutation. The runtime supplies an
/// implementation that bridges to `RaftShardStore`:
///
/// * `on_prepare_split` — locally creates the new per-shard Raft group on
///   this node (`bootstrap = false` for non-leader nodes; the leader
///   also drives the source-side rebalancing through the source
///   shard's existing Raft group).
/// * `on_create_namespace` — locally creates each initial shard's
///   per-shard Raft group.
///
/// All methods run after the control-plane log entry commits — i.e.
/// every method observes a deterministic, replicated view of the
/// shard map.
pub trait ApplyHook: Send + Sync + 'static {
    /// D28g: a shard's placed voters, delivered just before the
    /// `on_create_namespace` or `on_prepare_split` that creates it. Empty means
    /// every node votes. Default no-op.
    fn on_shard_members(&self, shard_id: ShardId, members: &[NodeId]) {
        let _ = (shard_id, members);
    }

    /// `shard_id` is being made while the members of the control plane have
    /// `disks`. Called before the `on_create_namespace` or `on_prepare_split`
    /// that creates it, but not when a snapshot is installed, which does not
    /// say. Default no-op.
    fn on_shard_disks(&self, shard_id: ShardId, disks: &BTreeMap<u64, kiseki_raft::DiskId>) {
        let _ = (shard_id, disks);
    }

    /// #342 / ADR-035 §2: the full set of draining nodes, after every
    /// `SetNodeDraining` apply and on snapshot install. Default no-op.
    fn on_draining_nodes(&self, draining: &std::collections::BTreeSet<NodeId>) {
        let _ = draining;
    }

    /// #342: one `SetNodeDraining` applied. Default no-op.
    fn on_node_draining(&self, node_id: NodeId, draining: bool) {
        let _ = (node_id, draining);
    }

    /// `I-O6`: what is in maintenance, whenever that was set, and on snapshot install. Default no-op.
    fn on_maintenance(&self, now: &kiseki_log::maintenance::InMaintenance) {
        let _ = now;
    }

    /// Called once per shard listed in `CreateNamespace`. Each node
    /// locally creates the shard's Raft group; node 1 (bootstrap)
    /// initializes it.
    fn on_create_namespace(
        &self,
        namespace_id: &str,
        tenant_id: OrgId,
        shard_id: ShardId,
        leader_node: NodeId,
    );

    /// The shards of a new namespace, before `on_create_namespace` is called for each of them.
    /// To open one takes about half a second, and the control plane's log waits meanwhile: they
    /// are opened side by side here. Default no-op.
    fn on_create_shards(&self, tenant_id: OrgId, shards: &[ShardId]) {
        let _ = (tenant_id, shards);
    }

    /// Called once per `CreateNamespace` command (after the per-shard
    /// `on_create_namespace` calls) AND once per namespace on
    /// `install_snapshot`. GH #192: this is the gateway-side
    /// registration seam — the runtime bridges it to
    /// `InMemoryGateway::add_namespace` so the volatile
    /// `CompositionStore.namespaces` map is re-populated from the
    /// control-plane Raft on restart (log replay) and on
    /// snapshot-driven catch-up, not only from the admin HTTP
    /// handler. PR #232: `fidelity` is the command's full
    /// creation-time namespace fidelity (tier policy, size-band
    /// pools, flags) so every registration path restores the
    /// creator's policy, not defaults. Default no-op for hooks that
    /// don't wire a gateway.
    fn on_namespace_applied(
        &self,
        namespace_id: &str,
        tenant_id: OrgId,
        fidelity: &super::commands::NamespaceFidelity,
    ) {
        let _ = (namespace_id, tenant_id, fidelity);
    }

    /// I-L17: a split of `parent` into itself and `new` is reserved, or was
    /// recorded before this node came by. The node opens `new` as a shard
    /// that takes nothing before its birth. That takes a second or more, and
    /// must not be waited for here. Default no-op.
    fn on_prepare_split(&self, parent: ShardId, new: ShardId) {
        let _ = (parent, new);
    }

    /// I-L17: the split that makes `new` is recorded. Called before the
    /// gateway's map names `new`, and returns when `new` is open here: a key
    /// must not be sent to a shard that is not there. At the install of a
    /// snapshot the map comes first, and such a write is refused. Default no-op.
    fn on_record_split(&self, new: ShardId) {
        let _ = new;
    }

    /// ADR-034 §2b: no node needs the log of the merged `shard` any more, and `left` answers in
    /// its place. The node ends it, which must not be waited for here. Default no-op.
    fn on_close_merged(&self, shard: ShardId, left: &ClosedShard) {
        let _ = (shard, left);
    }

    /// I-L17: the split that was to make `new` was given up. Default no-op.
    fn on_abandon_split(&self, new: ShardId) {
        let _ = new;
    }
}

/// GH #192: gateway-side namespace registration seam.
///
/// The control-plane Raft is the durable source of truth for the
/// namespace set, but the gateway's `CompositionStore.namespaces`
/// map (the thing `compositions.create` checks before every write)
/// is volatile — it used to be populated only by the admin HTTP
/// handler (`POST /admin/topology/namespaces`, issue #93 block) and
/// by the per-shard `NamespaceCreate` delta, which the hydrator
/// consumes exactly once (durable `last_applied_seq`). After a node
/// restart neither path re-fires, so every write returned
/// `NamespaceNotFound` until an operator re-ran setup-shards.
///
/// Implementations MUST be:
/// * **Idempotent** — re-registering an existing namespace is a
///   no-op. PR #232: the registration carries the command's full
///   creation-time fidelity, so keep-first and overwrite converge on
///   the same record at create time; keep-first additionally
///   preserves any post-create policy updates a live registration
///   may carry.
/// * **Fast and non-blocking** — called from the Raft apply path.
pub trait NamespaceRegistrar: Send + Sync + 'static {
    /// Ensure `namespace_id` is registered with the local gateway,
    /// carrying the full creation-time `fidelity` (PR #232).
    /// `namespace_id` is the control-plane string id (a UUID for
    /// every namespace the CLI / bench / admin API creates); non-UUID
    /// legacy ids are skipped by the production impl, matching the
    /// admin handler's behavior.
    fn register_namespace(
        &self,
        namespace_id: &str,
        tenant_id: OrgId,
        fidelity: &super::commands::NamespaceFidelity,
    );
}

/// No-op apply hook — used by unit tests and single-node setups
/// that don't need cluster-wide fan-out into per-shard Raft groups.
#[allow(dead_code)] // production runtime always wires `ShardStoreApplyHook`
pub struct NoopApplyHook;

impl ApplyHook for NoopApplyHook {
    fn on_create_namespace(&self, _: &str, _: OrgId, _: ShardId, _: NodeId) {}
}

/// Apply hook that bridges control-plane mutations to the per-node
/// `RaftShardStore`. Every node runs this hook on every applied
/// command, so a single consensus event drives cluster-wide
/// registration (and eventual retirement) of per-shard Raft groups.
///
/// Idempotent: every method short-circuits when the local
/// `RaftShardStore` already (or no longer) hosts the shard, so
/// replay through snapshot install + tail catch-up is safe.
///
/// **Membership initialization is NOT done here.** `create_shard`
/// only registers the per-shard Raft handle — it never calls
/// `Raft::initialize()`. The admin RPC handler that submitted the
/// command (`storage_admin::split_shard`) calls
/// `RaftShardStore::initialize_shard` separately on the new
/// leader node, AFTER the control-plane submit returns (which
/// guarantees commit on a majority). Decoupling the two phases
/// is what avoids the deadlock observed when leader
/// `Raft::initialize()` was inline with `create_shard`.
/// ADR-038 drain-time LAYOUTRECALL: this node's MDS layout manager and
/// the data-server address of every node. Every node applies
/// `SetNodeDraining`, so every node's MDS recalls its own layouts.
pub struct PnfsDrainRecall {
    mgr: Arc<kiseki_gateway::pnfs::MdsLayoutManager>,
    nodes: ClusterNodes,
}

impl PnfsDrainRecall {
    /// Build from the manager and the nodes, each with its DS address.
    pub fn new(mgr: Arc<kiseki_gateway::pnfs::MdsLayoutManager>, nodes: ClusterNodes) -> Self {
        Self { mgr, nodes }
    }

    fn ds_of(&self, node: u64) -> Option<String> {
        self.nodes.who_can_have().get(node)?.ds.clone()
    }

    /// Recall every layout naming `node`'s DS. Returns how many.
    pub fn on_drain(&self, node: u64, now_ms: u64) -> usize {
        let Some(addr) = self.ds_of(node) else {
            tracing::warn!(
                node,
                "drain: no pNFS DS address known for node; nothing recalled"
            );
            return 0;
        };
        self.mgr
            .recall_for_node(NodeId(node), &addr, now_ms, now_ms)
    }

    /// `node`'s drain was cancelled: new layouts may name its DS again.
    pub fn on_undrain(&self, node: u64) {
        if let Some(addr) = self.ds_of(node) {
            self.mgr.ds_drain_cancelled(&addr);
        }
    }

    /// Bring the layout manager in line with a whole draining set, as a
    /// snapshot install or the attach at boot delivers it: every known
    /// node in the set is recalled and excluded, every other is readmitted.
    pub fn sync(&self, draining: &std::collections::BTreeSet<u64>, now_ms: u64) {
        let nodes = self.nodes.who_can_have();
        let with_ds = nodes
            .iter()
            .filter_map(|(id, at)| Some((id, at.ds.as_ref()?)));
        for (node, addr) in with_ds {
            if draining.contains(&node) {
                self.mgr.recall_for_node(NodeId(node), addr, now_ms, now_ms);
            } else {
                self.mgr.ds_drain_cancelled(addr);
            }
        }
    }
}

/// Wall-clock ms for local side effects (cache invalidation, lease
/// windows), never for replicated state (#373).
fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Opens and closes this node's shards, each with its hydrator.
struct Shards {
    raft_store: Arc<kiseki_log::RaftShardStore>,
    self_node_id: u64,
    /// Default shard config for new shards.
    config: kiseki_log::ShardConfig,
    /// Optional composition-hydrator registry. When set, every
    /// `on_create_namespace` / `on_prepare_split` also registers the new
    /// shard with the registry so a per-shard hydrator task spawns
    /// alongside the per-shard Raft group. Without this the
    /// follower's composition store never installs Create deltas
    /// for non-bootstrap shards (the original Phase 16f wiring was
    /// single-shard); see `multi-node-raft.feature:310`.
    ///
    /// `OnceLock` (init-once, then read-only) because the registry
    /// is attached after the gateway's `CompositionStore` is built
    /// — which happens later in `runtime::run` than the apply hook
    /// itself. Pre-attach, `on_create_namespace` simply skips the
    /// registry step (no shards are committed before boot reaches
    /// the attach point in any normal flow).
    hydrator_registry: std::sync::OnceLock<Arc<kiseki_composition::HydratorRegistry>>,
    /// Where the control plane runs, and with it the hydrators.
    runtime: std::sync::OnceLock<tokio::runtime::Handle>,
    /// The merged shards that are closed, also those that have not ended here yet.
    closed: std::sync::Mutex<BTreeMap<uuid::Uuid, ClosedShard>>,
}

/// So many shards of a new namespace are opened at the same time (measured, ADR-033 §1a).
const AT_ONCE: usize = 32;

/// Do `each` of all, [`AT_ONCE`] at a time.
fn side_by_side<T: Sync>(all: &[T], each: impl Fn(&T) + Sync) {
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|threads| {
        for _ in 0..all.len().min(AT_ONCE) {
            threads.spawn(|| {
                while let Some(one) =
                    all.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                {
                    each(one);
                }
            });
        }
    });
}

impl Shards {
    /// What the opener's thread does with a job.
    fn work(&self, job: Job) -> Result<(), String> {
        // A hydrator is a task of that runtime.
        let _inside = self.runtime.get().map(tokio::runtime::Handle::enter);
        match job {
            Job::Open { parent, new } => {
                let closed = || self.closed_as(parent).map(|left| left.tenant);
                let Some(tenant_id) = self.raft_store.shard_tenant(parent).or_else(closed) else {
                    if self.raft_store.has_shard(parent) {
                        return Err("whose the shard is cannot be read now".into());
                    }
                    tracing::error!(source = %parent.0, new = %new.0, "apply hook: a split of a shard that this node does not host; the new shard is not opened here");
                    return Ok(());
                };
                self.create_shard_idempotent(new, tenant_id, Some(parent))?;
            }
            Job::Close(new) => {
                if let Some(registry) = self.hydrator_registry.get() {
                    registry.unregister(new);
                }
                // The id is never used again. Whoever deletes its files asks again for its end.
                self.raft_store.retire_shard(new);
            }
            Job::Remove(gone) => self.remove_files(gone),
            Job::LetGo(gone) => {
                let left = self
                    .closed_as(gone)
                    .ok_or("nobody said what is left of it")?;
                let registry = self.hydrator_registry.get();
                let registry = registry.ok_or("the hydrators are not here yet")?;
                registry.unregister(gone);
                // What it still stores of the shard would be there after others have dropped
                // what is left.
                if !registry.has_ended(gone) {
                    return Err("its hydrator is still at work".into());
                }
                self.raft_store.is_closed(gone, left);
                if !self.raft_store.retire_shard(gone) {
                    return Err("its Raft group still writes".into());
                }
                let gone = self.raft_store.remove_leftovers(gone);
                gone.map_err(|e| format!("its files cannot be deleted: {e}"))?;
            }
        }
        Ok(())
    }

    fn closed_as(&self, shard: ShardId) -> Option<ClosedShard> {
        let closed = self.closed.lock();
        let closed = closed.unwrap_or_else(std::sync::PoisonError::into_inner);
        closed.get(&shard.0).cloned()
    }

    /// The id is never used again. What cannot be deleted now is found at the next start, and
    /// when old system keys are retired.
    fn remove_files(&self, gone: ShardId) {
        match self.raft_store.remove_leftovers(gone) {
            Ok(()) => tracing::info!(shard = %gone.0, "the files of a closed shard are deleted"),
            Err(e) => {
                tracing::warn!(shard = %gone.0, error = %e, "the files of a closed shard stay for now");
            }
        }
    }

    /// Stops the process, as [`ShardStoreApplyHook::on_create_namespace`] does, if one cannot be
    /// opened.
    fn open_side_by_side(&self, tenant_id: OrgId, shards: &[ShardId]) {
        // A hydrator is a task of the runtime that applies the command.
        let here = tokio::runtime::Handle::try_current().ok();
        side_by_side(shards, |shard| {
            let _inside = here.as_ref().map(tokio::runtime::Handle::enter);
            self.create_shard_idempotent(*shard, tenant_id, None)
                .expect("only the new shard of a split tells that it cannot be opened");
        });
    }

    /// `parent`: the shard whose split makes this one (I-L17).
    fn create_shard_idempotent(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        parent: Option<ShardId>,
    ) -> Result<(), String> {
        if self.raft_store.has_shard(shard_id) {
            tracing::debug!(
                shard_id = %shard_id.0,
                "control-plane apply hook: shard already exists locally — skipping create",
            );
            // Still register with the hydrator registry even if the
            // Raft group already exists locally: on replay through
            // snapshot install + tail catch-up the apply hook re-
            // fires, and we want every known shard to have a poll
            // loop. `register` is itself idempotent.
            if let Some(registry) = self.hydrator_registry.get() {
                registry.register(shard_id);
            } else {
                // Pre-attach window. Covered only by the runtime's
                // POST-attach drain pass — the pre-attach pass is a
                // snapshot and cannot see this apply (GH #192).
                tracing::debug!(
                    shard_id = %shard_id.0,
                    "apply hook: hydrator registry not attached yet — \
                     post-attach drain pass will cover this shard (GH #192)",
                );
            }
            return Ok(());
        }
        // `raft_addr=None` because the listener is already running
        // (the runtime called `ensure_listener_started` before this
        // store was constructed); subsequent shards register via the
        // already-cached `RegistryHandle` inside RaftShardStore.
        // Neither call initializes membership.
        match parent {
            Some(parent) => {
                self.raft_store
                    .create_child_shard(shard_id, tenant_id, parent, None)?;
            }
            None => self.raft_store.create_shard(
                shard_id,
                tenant_id,
                kiseki_common::ids::NodeId(self.self_node_id),
                self.config.clone(),
                None,
            ),
        }
        // The hydrator registry must learn about every per-shard
        // Raft group this node hosts. Without this the composition
        // hydrator only polls the bootstrap shard and Create deltas
        // on every other shard go unapplied on followers (the bug
        // root-caused 2026-05-18).
        let hydrator_attached = if let Some(registry) = self.hydrator_registry.get() {
            registry.register(shard_id);
            true
        } else {
            false
        };
        tracing::info!(
            shard_id = %shard_id.0,
            tenant_id = %tenant_id.0,
            self_node_id = self.self_node_id,
            hydrator_attached,
            "control-plane apply hook: registered per-shard Raft group locally",
        );
        Ok(())
    }
}

pub struct ShardStoreApplyHook {
    raft_store: Arc<kiseki_log::RaftShardStore>,
    /// This node's id — recorded for tracing only; the apply hook
    /// no longer differentiates leader vs follower behavior.
    self_node_id: u64,
    shards: Arc<Shards>,
    /// Opens the shards of splits apart from the control plane's log.
    opener: ShardOpener,
    /// ADR-038: recall pNFS layouts naming a node when it starts
    /// draining. Attached late, like the hydrator registry, because the
    /// MDS layout manager is built after the control-plane Raft.
    pnfs_recall: std::sync::OnceLock<PnfsDrainRecall>,
    /// This node's native lease store (I-NG14), attached once the native
    /// server exists. A replicated drain of this node puts it in drain
    /// mode; a cancel takes it out.
    lease_drain: std::sync::OnceLock<Arc<kiseki_gateway::native::lease_drain::LeaseDrain>>,
    /// GH #192: gateway namespace registrar. Same late-attachment
    /// shape as `hydrator_registry` (the gateway is constructed
    /// after the control-plane Raft). Pre-attach applies (restart
    /// log replay racing boot) are recovered by the explicit
    /// `rehydrate_gateway_namespaces` drain pass the runtime runs
    /// right after attaching — attach-then-drain leaves no window.
    namespace_registrar: std::sync::OnceLock<Arc<dyn NamespaceRegistrar>>,
}

impl ShardStoreApplyHook {
    /// Delete the files of a shard whose split was given up, or that was merged and is closed,
    /// after all that the log has asked for until now. Only for one that the state of the control
    /// plane has as such.
    pub(crate) fn remove_files_of(&self, gone: ShardId) {
        self.opener.push(Job::Remove(gone));
    }

    /// Build a hook bound to the given `RaftShardStore`. The
    /// composition-hydrator registry is attached separately via
    /// [`Self::attach_hydrator_registry`] because the registry
    /// needs the gateway's `CompositionStore` handle which isn't
    /// constructed until later in `runtime::run`.
    #[must_use]
    pub fn new(raft_store: Arc<kiseki_log::RaftShardStore>, self_node_id: u64) -> Self {
        let shards = Arc::new(Shards {
            raft_store: Arc::clone(&raft_store),
            self_node_id,
            config: kiseki_log::ShardConfig::default(),
            hydrator_registry: std::sync::OnceLock::new(),
            runtime: std::sync::OnceLock::new(),
            closed: std::sync::Mutex::default(),
        });
        let opens = Arc::clone(&shards);
        Self {
            raft_store,
            self_node_id,
            shards,
            opener: ShardOpener::start(move |job| opens.work(job)),
            pnfs_recall: std::sync::OnceLock::new(),
            lease_drain: std::sync::OnceLock::new(),
            namespace_registrar: std::sync::OnceLock::new(),
        }
    }

    /// Attach the composition-hydrator registry to an existing
    /// hook. Once attached, every shard the apply hook locally
    /// registers (on create or split) also gets a per-shard
    /// hydrator task. Idempotent — calling twice keeps the first
    /// registry.
    pub fn attach_hydrator_registry(&self, registry: Arc<kiseki_composition::HydratorRegistry>) {
        // The closed shards that wait for it are tried again each second.
        let _ = self.shards.hydrator_registry.set(registry);
    }

    /// Attach this node's native lease store (ADR-042 §16.1 phase 6,
    /// I-NG14), then apply the drain state already replicated, so a drain
    /// applied before the native server existed is not missed.
    pub fn attach_lease_drain(&self, leases: Arc<kiseki_gateway::native::lease_drain::LeaseDrain>) {
        let _ = self.lease_drain.set(leases);
        let draining = self
            .raft_store
            .draining_nodes()
            .contains(&self.self_node_id);
        self.sync_lease_drain(draining);
    }

    fn sync_lease_drain(&self, draining: bool) {
        let Some(leases) = self.lease_drain.get() else {
            return;
        };
        if draining {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
            leases.begin(now_ms);
        } else {
            leases.end();
        }
    }

    /// ADR-038: attach this node's pNFS MDS layout manager, so a drain
    /// applied here recalls the layouts that name the draining node's
    /// data server. Idempotent.
    ///
    /// At attach the already-replicated draining set is applied, so a
    /// drain applied before the layout manager existed is not missed.
    pub fn attach_pnfs_recall(&self, recall: PnfsDrainRecall) {
        let _ = self.pnfs_recall.set(recall);
        if let Some(recall) = self.pnfs_recall.get() {
            recall.sync(&self.raft_store.draining_nodes(), wall_ms());
        }
    }

    /// GH #192: attach the gateway namespace registrar. Once
    /// attached, every applied `CreateNamespace` (live submit, log
    /// replay after restart, snapshot install) registers the
    /// namespace with the local gateway's composition store.
    /// Idempotent — calling twice keeps the first registrar.
    pub fn attach_namespace_registrar(&self, registrar: Arc<dyn NamespaceRegistrar>) {
        let _ = self.namespace_registrar.set(registrar);
    }
}

impl ApplyHook for ShardStoreApplyHook {
    fn on_draining_nodes(&self, draining: &std::collections::BTreeSet<NodeId>) {
        let ids: std::collections::BTreeSet<u64> = draining.iter().map(|n| n.0).collect();
        if let Some(recall) = self.pnfs_recall.get() {
            recall.sync(&ids, wall_ms());
        }
        self.raft_store.set_draining_nodes(ids);
        self.sync_lease_drain(draining.contains(&NodeId(self.self_node_id)));
    }

    fn on_maintenance(&self, now: &kiseki_log::maintenance::InMaintenance) {
        self.raft_store.maintenance().set(now.clone());
    }

    fn on_node_draining(&self, node_id: NodeId, draining: bool) {
        self.raft_store.set_node_draining(node_id.0, draining);
        if node_id.0 == self.self_node_id {
            self.sync_lease_drain(draining);
        }
        if draining {
            if let Some(recall) = self.pnfs_recall.get() {
                // A local side effect (cache invalidation), not replicated
                // state, so the wall clock is fine here (#373 is about
                // state the apply computes).
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                let recalled = recall.on_drain(node_id.0, now_ms);
                tracing::info!(
                    node = node_id.0,
                    recalled,
                    "pNFS layouts recalled for drain (ADR-038)"
                );
            }
        } else if let Some(recall) = self.pnfs_recall.get() {
            recall.on_undrain(node_id.0);
        }
    }

    fn on_shard_disks(&self, shard_id: ShardId, disks: &BTreeMap<u64, kiseki_raft::DiskId>) {
        self.raft_store.note_new_shard(shard_id, disks);
    }

    fn on_shard_members(&self, shard_id: ShardId, members: &[NodeId]) {
        self.raft_store
            .set_shard_voters(shard_id, members.iter().map(|n| n.0).collect());
    }

    fn on_create_namespace(
        &self,
        _namespace_id: &str,
        tenant_id: OrgId,
        shard_id: ShardId,
        leader_node: NodeId,
    ) {
        self.shards
            .create_shard_idempotent(shard_id, tenant_id, None)
            .expect("only the new shard of a split tells that it cannot be opened");
        // GH #101: every node registers the group locally above; the
        // assigned `leader_node` additionally initializes membership so
        // it becomes this shard's Raft leader. Distributing the
        // initialize call across each shard's assigned leader is what
        // fans leadership out across the cluster — the previous
        // centralized path (control-plane leader initializes all of a
        // namespace's shards) left every leader on one node. `on_split`
        // deliberately does NOT do this: `StorageAdminService::split_shard`
        // initializes the new shard explicitly on its new leader, so
        // adding it here would double-init the same group.
        if leader_node.0 == self.self_node_id {
            self.raft_store.begin_shard_when_safe(shard_id);
        }
    }

    fn on_create_shards(&self, tenant_id: OrgId, shards: &[ShardId]) {
        if shards.len() > 1 {
            self.shards.open_side_by_side(tenant_id, shards);
        }
    }

    fn on_namespace_applied(
        &self,
        namespace_id: &str,
        tenant_id: OrgId,
        fidelity: &super::commands::NamespaceFidelity,
    ) {
        if let Some(registrar) = self.namespace_registrar.get() {
            registrar.register_namespace(namespace_id, tenant_id, fidelity);
        } else {
            // Pre-attach window (boot replay racing gateway
            // construction). Safe to skip: the runtime's
            // attach-then-drain pass (`rehydrate_gateway_namespaces`)
            // re-enumerates the state machine's namespace set right
            // after attaching the registrar.
            tracing::debug!(
                namespace_id,
                "apply hook: namespace registrar not attached yet — \
                 boot drain pass will cover this namespace (GH #192)",
            );
        }
    }

    fn on_prepare_split(&self, parent: ShardId, new: ShardId) {
        if let Ok(here) = tokio::runtime::Handle::try_current() {
            let _ = self.shards.runtime.set(here);
        }
        self.opener.push(Job::Open { parent, new });
    }

    fn on_record_split(&self, new: ShardId) {
        self.opener.wait_open(new);
    }

    fn on_abandon_split(&self, new: ShardId) {
        self.opener.push(Job::Close(new));
    }

    fn on_close_merged(&self, shard: ShardId, left: &ClosedShard) {
        {
            let closed = self.shards.closed.lock();
            let mut closed = closed.unwrap_or_else(std::sync::PoisonError::into_inner);
            closed.insert(shard.0, left.clone());
        }
        self.opener.push(Job::LetGo(shard));
    }
}

/// Cluster-wide control-plane Raft store.
///
/// Who asked can be a tenant's admin, and it can be on record for one: node numbers, and no address (D39d).
/// `forward request to` is what callers look for.
fn not_written(
    error: openraft::errors::RaftError<C, openraft::errors::ClientWriteError<C>>,
) -> std::io::Error {
    use openraft::errors::{ClientWriteError, RaftError};
    let why = match error {
        RaftError::APIError(ClientWriteError::ForwardToLeader(to)) => {
            let to = to
                .leader_id
                .map_or("nobody yet".to_owned(), |n| format!("node {n}"));
            format!("has to forward request to: {to}")
        }
        other => other.to_string(),
    };
    std::io::Error::other(format!("control client_write: {why}"))
}

/// Owns one `Raft<ControlTypeConfig>` handle plus the state machine
/// `Arc`. Construction registers the group with the supplied
/// `RegistryHandle` (the multiplexed listener) so cross-node RPCs
/// for `CONTROL_RAFT_GROUP_ID` route in.
pub struct OpenRaftControlStore {
    raft: Raft<C, ControlStateMachine>,
    /// Raft transport address per node, for the I-CS2 `read_index` aux RPC
    /// to the control-plane leader.
    /// Where the leader is, whoever it is.
    nodes: ClusterNodes,
    /// This node's Raft id.
    node_id: u64,
    /// The disk that it keeps the log on.
    disk: Option<kiseki_raft::DiskId>,
    /// Who has left the cluster.
    left: kiseki_raft::Left,
    /// State machine handle — exposed via `state()` so future
    /// read-side admin RPCs can read the namespace shard map
    /// without going through Raft.
    state: ControlStateMachine,
    /// Optional metrics — `None` for tests, `Some` in production.
    /// Wired by `with_metrics(...)` after construction.
    metrics: Option<Arc<super::ClusterControlMetrics>>,
}

/// I-CS2: on the control-plane leader, the `ReadIndex`-confirmed log
/// index; `None` when this node cannot confirm one (not leader, quorum
/// lost). An empty log confirms 0.
async fn leader_read_index(raft: &Raft<C, ControlStateMachine>) -> Option<u64> {
    raft.ensure_linearizable(openraft::ReadPolicy::ReadIndex)
        .await
        .ok()
        .map(|id| id.as_ref().map_or(0, RaftLogId::index))
}

/// One step of [`OpenRaftControlStore::wait_for_voters_applied`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VotersWaitStep {
    /// Every voter has matched the target.
    Matched,
    /// Keep waiting.
    Wait,
    /// This node is no longer leader, so it cannot see the voters.
    LostLeadership,
}

/// Decide a wait step from this node's role and its replication view.
///
/// Re-review of the I-C2b fix (M1): a node that stopped leading cannot
/// tell whether every voter matched, so the wait fails instead of
/// returning `Ok`. A retention hold acked on that `Ok` could miss a voter
/// that never appended it. A leader with no replication map has no
/// follower to wait for.
fn voters_wait_step(is_leader: bool, matched: Option<&[u64]>, target: u64) -> VotersWaitStep {
    match (is_leader, matched) {
        (false, _) => VotersWaitStep::LostLeadership,
        (true, None) => VotersWaitStep::Matched,
        (true, Some(m)) if m.iter().all(|&i| i >= target) => VotersWaitStep::Matched,
        (true, Some(_)) => VotersWaitStep::Wait,
    }
}

impl OpenRaftControlStore {
    /// The scope of an active retention hold, as this replica has applied
    /// it. A follower may lag the leader.
    pub async fn retention_hold_scope(
        &self,
        hold_id: &str,
    ) -> Option<super::commands::RetentionHoldScope> {
        self.state.retention_hold(hold_id).await.map(|r| r.scope)
    }

    /// I-T4: one access request, as this replica has applied it.
    pub async fn access_request(
        &self,
        request_id: &str,
    ) -> Option<kiseki_control::iam::AccessRequest> {
        self.state.access_request(request_id).await
    }

    /// Build the control-plane Raft group and register it with the
    /// multiplexed listener.
    ///
    /// * `peers` — full peer list (including this node). Always
    ///   uses the multiplexed TCP transport (ADR-041); the runtime
    ///   only constructs this store in multi-node mode (gate:
    ///   `KISEKI_RAFT_PEERS` names several nodes), so there is no single-node
    ///   stub-network branch.
    /// * `data_dir` — when `Some`, the Raft log is persisted to
    ///   `<dir>/raft/cluster_control/` so the control-plane
    ///   group's membership and committed entries survive node
    ///   restart. The BDD harness's `@leader-change` scenarios
    ///   stress this: every node cycles through kill+restart
    ///   during a single test session, and without persistence the
    ///   restarted nodes lose all knowledge of the cluster's
    ///   leader / membership and the group eventually wedges with
    ///   `forward request to: None, None`. With the persistent log
    ///   backing, the restarted node rejoins via `AppendEntries`
    ///   from the surviving leader.
    /// * `registry` — handle to the shared multiplexed listener.
    /// * `apply_hook` — runtime-supplied bridge to per-shard Raft
    ///   groups (see `ApplyHook` doc above).
    /// * `bootstrap` — true on the seed node, and on no other. The seed
    ///   begins the group, once all nodes have answered that they do not
    ///   have it. A group that has begun stays as it is.
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        node_id: u64,
        nodes: impl Into<ClusterNodes>,
        data_dir: Option<&std::path::Path>,
        registry: &RegistryHandle,
        apply_hook: Arc<dyn ApplyHook>,
        bootstrap: bool,
        metrics: Option<Arc<super::ClusterControlMetrics>>,
        shard_map: Option<Arc<kiseki_control::shard_topology::NamespaceShardMapStore>>,
        reclaim_fence: Option<Arc<kiseki_chunk::ReclaimFence>>,
    ) -> Result<Self, std::io::Error> {
        let nodes = nodes.into();
        let config = KisekiRaftConfig::default_config();
        let disk = registry.disk();
        // State machine owns the apply hook — fires from inside
        // `RaftStateMachine::apply` on every node so the cluster-
        // wide fan-out happens deterministically with consensus.
        // Metrics are attached BEFORE `Raft::new` so the clone
        // openraft retains internally sees the same metrics
        // handle (the engine's apply runs on its own clone, not
        // on the one we hold via `self.state`).
        let mut state_machine = ControlStateMachine::with_apply_hook(apply_hook);
        if let Some(m) = metrics.as_ref() {
            state_machine = state_machine.with_apply_metrics(Arc::clone(m));
        }
        // ADR-033 §5: hydrate the gateway-readable shard map on every
        // apply. Without this binding the gateway falls back to the
        // namespace's single primary `comp.shard_id` for every write,
        // and multi-shard fanout is dead code.
        if let Some(sm) = shard_map.as_ref() {
            state_machine = state_machine.with_shard_map(Arc::clone(sm));
        }
        // ADR-051 rev 2 / D28e: the local chunk store's reclaim fence
        // reads the replicated hold count.
        let reclaim_fence_for_hook = reclaim_fence.clone();
        if let Some(f) = reclaim_fence {
            state_machine = state_machine.with_reclaim_fence(f);
        }
        if let Some(dir) = data_dir {
            let path = dir.join("raft").join("cluster_control.snapshot");
            state_machine = state_machine.with_snapshot_path(path);
        }

        let network = TcpNetworkFactory::<C>::new(CONTROL_RAFT_GROUP_ID);

        // Persistent log store when `data_dir` is set; otherwise
        // in-memory.
        let raft = if let Some(dir) = data_dir {
            let raft_dir = dir.join("raft");
            std::fs::create_dir_all(&raft_dir).ok();
            let log_path = raft_dir.join("cluster_control");
            let mut log_store = FjallRaftLogStore::<C>::open(&log_path).map_err(|e| {
                std::io::Error::other(format!(
                    "control raft log store {}: {e}",
                    log_path.display()
                ))
            })?;
            // Re-review of the I-C2b fix (H1): `appended` lives in memory,
            // so a restarted node would open its fence with an acked hold
            // still unapplied in its own log. Everything this log holds
            // counts as appended before Raft can apply or the fence open.
            if let Some(f) = reclaim_fence_for_hook.as_ref() {
                let st = openraft::storage::RaftLogStorage::get_log_state(&mut log_store).await?;
                if let Some(last) = st.last_log_id.as_ref() {
                    f.note_appended(openraft::log_id::RaftLogId::index(last));
                }
            }
            kiseki_raft::open(
                (node_id, disk),
                config,
                network,
                log_store,
                state_machine.clone(),
            )
            .await
        } else {
            let log_store = MemLogStore::<C>::new();
            kiseki_raft::open(
                (node_id, disk),
                config,
                network,
                log_store,
                state_machine.clone(),
            )
            .await
        };
        let raft = raft.map_err(|e| std::io::Error::other(format!("control raft init: {e}")))?;

        // Register with the multiplexed listener BEFORE initialize()
        // — otherwise the leader's first AppendEntries on followers
        // races against group registration and the follower returns
        // unknown_shard.
        // D28e (review of the I-C2b build, H1): a follower closes its
        // reclaim fence for an incoming entry before it can ack it, so a
        // hold acked once every voter appended it is never missed by a
        // voter that has not applied it yet.
        let on_append: Option<Arc<dyn Fn(u64) + Send + Sync>> = reclaim_fence_for_hook.map(|f| {
            Arc::new(move |index: u64| f.note_appended(index)) as Arc<dyn Fn(u64) + Send + Sync>
        });
        registry.register_shard_with_append_hook::<C, ControlStateMachine>(
            CONTROL_RAFT_GROUP_ID,
            Arc::new(raft.clone()),
            on_append,
        );
        // I-CS2: a follower's object read asks this group's leader for a
        // `ReadIndex`-confirmed index (the namespace registry and shard map
        // as of the request).
        let read_index_raft = raft.clone();
        registry.register_aux(
            CONTROL_RAFT_GROUP_ID,
            crate::clock_watch::answering(kiseki_log::intent_sync::build_read_index_dispatcher(
                Arc::new(move || {
                    let raft = read_index_raft.clone();
                    Box::pin(async move { leader_read_index(&raft).await })
                }),
            )),
        );

        let left = kiseki_raft::Left::default();
        let tended = kiseki_raft::Tended {
            group: CONTROL_RAFT_GROUP_ID,
            node: node_id,
            disk,
            // Who votes is settled at the start: a node that comes later gets no seat by this.
            voters: nodes.who_can_have().raft().clone(),
            begins: bootstrap,
            seats: data_dir.map(|dir| dir.join("raft").join("cluster_control.voters")),
            tls: None,
            left: left.clone(),
        };
        tended.start(raft.clone()).await?;

        Ok(Self {
            raft,
            nodes,
            node_id,
            disk,
            left,
            state: state_machine,
            metrics,
        })
    }

    /// Where this node notes which nodes have left the cluster: they lose their votes here.
    #[must_use]
    pub fn left(&self) -> &kiseki_raft::Left {
        &self.left
    }

    /// I-CS2: a control-plane log index the leader confirmed by `ReadIndex`
    /// after this call began. Every command committed when the call began
    /// is at or below it. Asked of the leader over the `read_index` aux RPC
    /// when this node does not lead.
    ///
    /// # Errors
    /// No known leader, no address for it, or the leader could not confirm.
    pub async fn confirmed_read_index(&self) -> std::io::Result<u64> {
        let leader = self
            .raft
            .current_leader()
            .await
            .ok_or_else(|| std::io::Error::other("control plane: no leader"))?;
        if leader == self.node_id {
            return leader_read_index(&self.raft)
                .await
                .ok_or_else(|| std::io::Error::other("control plane: ReadIndex failed"));
        }
        let nodes = self.nodes.who_can_have();
        let addr = nodes
            .raft()
            .get(&leader)
            .ok_or_else(|| std::io::Error::other("control plane: no address for the leader"))?;
        kiseki_log::intent_sync::fetch_read_index(addr, CONTROL_RAFT_GROUP_ID, None).await
    }

    /// I-CS2: the highest control-plane log index this node has applied.
    /// The apply hook and the shard-map hydration run inside apply, so the
    /// gateway's namespace registry and shard map reflect every command at
    /// or below it.
    #[must_use]
    pub fn applied_index(&self) -> u64 {
        self.raft
            .metrics()
            .borrow_watched()
            .last_applied
            .as_ref()
            .map_or(0, RaftLogId::index)
    }

    /// Wait until this node has applied every command that was committed when
    /// the call began.
    ///
    /// # Errors
    /// The control plane cannot confirm how far that is, or this node is not
    /// there `within` the time.
    pub(crate) async fn catch_up(&self, within: std::time::Duration) -> std::io::Result<()> {
        let applied = async {
            let confirmed = self.confirmed_read_index().await?;
            while self.applied_index() < confirmed {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            Ok(())
        };
        let late = |_| std::io::Error::other("control plane: this node lags behind");
        tokio::time::timeout(within, applied).await.map_err(late)?
    }

    /// Borrow the underlying state machine — for tests and read-side
    /// admin RPCs that want to inspect the namespace map without
    /// going through Raft.
    #[must_use]
    #[allow(dead_code)] // wired when read-side admin RPCs land
    pub fn state(&self) -> ControlStateMachine {
        self.state.clone()
    }

    /// The current voters as `(raft_id, addr)`, for binding a forwarding
    /// node's certificate to one of them (D41).
    #[must_use]
    pub fn voters(&self) -> Vec<(u64, String)> {
        let metrics = self.raft.metrics();
        let m = metrics.borrow_watched();
        let membership = m.membership_config.membership();
        let voters: std::collections::BTreeSet<u64> = membership.voter_ids().collect();
        membership
            .nodes()
            .filter(|(id, _)| voters.contains(id))
            .map(|(id, node)| (*id, node.addr.clone()))
            .collect()
    }

    /// [`kiseki_raft::voters_change`], for this node.
    #[must_use]
    pub fn voters_change(&self) -> bool {
        let metrics = self.raft.metrics();
        let m = metrics.borrow_watched();
        let members = m.membership_config.membership();
        kiseki_raft::voters_change(members, self.node_id, self.disk)
    }

    /// Borrow the underlying Raft handle.
    #[must_use]
    #[allow(dead_code)] // exposed for tests
    pub fn raft(&self) -> &Raft<C, ControlStateMachine> {
        &self.raft
    }

    /// Submit a `ControlCommand` through Raft. Returns the typed
    /// `ControlResponse` once consensus commits the entry.
    ///
    /// Apply hooks fire from inside `RaftStateMachine::apply` on
    /// every node — the leader's apply runs first (commit ⇒ apply
    /// before this `await` returns), followers' applies catch up
    /// in lockstep. Idempotency on `ApplyHook::on_*` keeps the
    /// race safe.
    #[tracing::instrument(skip(self), fields(cmd = %cmd, op = super::ClusterControlMetrics::op_label(&cmd)))]
    pub async fn submit(&self, cmd: ControlCommand) -> Result<ControlResponse, std::io::Error> {
        let op = super::ClusterControlMetrics::op_label(&cmd);
        let started = std::time::Instant::now();
        let result = self.raft.client_write(cmd).await.map_err(not_written);
        let elapsed = started.elapsed();
        if let Some(m) = self.metrics.as_ref() {
            let outcome = match &result {
                Ok(_) => super::metrics::outcome::OK,
                // openraft's `ForwardToLeader` error variant
                // surfaces as a string with `forward request to:`
                // — match heuristically so the `forward` outcome
                // tracks election windows separately from generic
                // errors.
                Err(e) if e.to_string().contains("forward request to") => {
                    super::metrics::outcome::FORWARD
                }
                Err(_) => super::metrics::outcome::ERROR,
            };
            m.record_submit(op, outcome, elapsed);
        }
        result.map(|r| r.response().clone())
    }

    /// Submit `cmd` and wait until every voter's `matched` log index
    /// reaches the committed entry — so the apply hook has fired on
    /// every voter before this returns.
    ///
    /// Without this barrier, callers that depend on side effects of
    /// the apply hook (e.g. `ShardStoreApplyHook::on_create_namespace`
    /// creating per-shard Raft groups on followers, or
    /// `ControlStateMachine::hydrate_shard_map` populating the
    /// gateway-readable shard map) race against follower replication:
    /// `submit` returns once the LEADER applies, but followers'
    /// applies happen asynchronously over `AppendEntries`. The 2026-05-18
    /// slow-tier RCA pinned this race to 6-node EC GET-from-followers
    /// returning 404 immediately after a bootstrap-time
    /// `CreateNamespace`.
    ///
    /// `matched` on the leader's replication metric is the highest log
    /// index a follower has confirmed *receiving* (not strictly
    /// applying). For our case it's a good-enough proxy — openraft's
    /// apply task drains the log monotonically and apply latency on
    /// the follower side is sub-millisecond once an entry lands. A
    /// tiny tail sleep after the matched check absorbs that gap.
    pub async fn submit_and_wait_for_voters(
        &self,
        cmd: ControlCommand,
        deadline: std::time::Duration,
    ) -> Result<ControlResponse, std::io::Error> {
        let op = super::ClusterControlMetrics::op_label(&cmd);
        let started = std::time::Instant::now();
        let result = self.raft.client_write(cmd).await.map_err(not_written);
        let resp = match result {
            Ok(r) => r,
            Err(e) => {
                if let Some(m) = self.metrics.as_ref() {
                    let outcome = if e.to_string().contains("forward request to") {
                        super::metrics::outcome::FORWARD
                    } else {
                        super::metrics::outcome::ERROR
                    };
                    m.record_submit(op, outcome, started.elapsed());
                }
                return Err(e);
            }
        };
        let target_index = RaftLogId::index(resp.log_id());
        self.wait_for_voters_applied(target_index, deadline).await?;
        if let Some(m) = self.metrics.as_ref() {
            m.record_submit(op, super::metrics::outcome::OK, started.elapsed());
        }
        Ok(resp.response().clone())
    }

    /// D28e: whether this node has applied everything the current leader
    /// committed, so its hold set is complete. True only when a leader is
    /// known, this node's `committed` log id is from the current term
    /// (every leader commits a blank entry of its term first, after every
    /// entry committed before it), and `last_applied` has reached it.
    #[must_use]
    pub(crate) fn caught_up_with_leader(
        has_leader: bool,
        current_term: u64,
        committed: Option<(u64, u64)>,
        last_applied_index: Option<u64>,
    ) -> bool {
        let Some((committed_term, committed_index)) = committed else {
            return false;
        };
        has_leader
            && committed_term == current_term
            && last_applied_index.is_some_and(|a| a >= committed_index)
    }

    /// D28e: keep `fence`'s catch-up flag equal to
    /// [`Self::caught_up_with_leader`] for this node's Raft metrics,
    /// re-evaluated on every metrics change. Runs until the Raft stops.
    pub fn spawn_reclaim_fence_watch(&self, fence: Arc<kiseki_chunk::ReclaimFence>) {
        let mut rx = self.raft.metrics();
        tokio::spawn(async move {
            loop {
                let caught_up = {
                    let m = rx.borrow_watched();
                    Self::caught_up_with_leader(
                        m.current_leader.is_some(),
                        m.current_term,
                        m.committed
                            .as_ref()
                            .map(|c| (c.committed_leader_id().term, RaftLogId::index(c))),
                        m.last_applied.as_ref().map(RaftLogId::index),
                    )
                };
                fence.set_caught_up(caught_up);
                if rx.changed().await.is_err() {
                    fence.set_caught_up(false);
                    return;
                }
            }
        });
    }

    /// Poll openraft metrics until every replication peer's `matched`
    /// log index reaches `target_index`. Returns Ok on success or a
    /// timeout error after `deadline`.
    ///
    /// On a non-leader the leader's per-follower replication state
    /// isn't observable from this node — fall back to a leader-local
    /// applied-index check.
    pub async fn wait_for_voters_applied(
        &self,
        target_index: u64,
        deadline: std::time::Duration,
    ) -> Result<(), std::io::Error> {
        let stop = std::time::Instant::now() + deadline;
        loop {
            let m = self.raft.metrics().borrow_watched().clone();
            let leader_applied = m.last_applied.as_ref().map_or(0, RaftLogId::index);
            if leader_applied < target_index {
                if std::time::Instant::now() > stop {
                    return Err(std::io::Error::other(format!(
                        "control-plane leader did not apply through {target_index} within {deadline:?}",
                    )));
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                continue;
            }
            let matched = m.replication.as_ref().map(|repl| {
                repl.values()
                    .map(|l| l.as_ref().map_or(0, RaftLogId::index))
                    .collect::<Vec<_>>()
            });
            let verdict = voters_wait_step(
                m.state == openraft::ServerState::Leader,
                matched.as_deref(),
                target_index,
            );
            if verdict == VotersWaitStep::LostLeadership {
                return Err(std::io::Error::other(format!(
                    "control-plane leadership lost before every voter matched {target_index}",
                )));
            }
            if verdict == VotersWaitStep::Matched {
                // Small tail sleep so the follower's apply task drains
                // the in-flight entry before the caller proceeds.
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                return Ok(());
            }
            if std::time::Instant::now() > stop {
                return Err(std::io::Error::other(format!(
                    "control-plane voters did not match through {target_index} within {deadline:?}",
                )));
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// GH #192: re-hydrate gateway-side namespace wiring from the
    /// control-plane state machine's current namespace set.
    ///
    /// The runtime calls this once at boot, AFTER (a) the gateway +
    /// composition store exist and (b) the namespace registrar and
    /// hydrator registry are attached to the apply hook. Ordering
    /// contract: **attach first, then drain** — an apply that fires
    /// before the attach is recovered here (it already mutated the
    /// state machine we enumerate), and an apply that fires after
    /// the attach goes through the hook directly. Both paths are
    /// idempotent, so the overlap is harmless.
    ///
    /// `register_shard` is invoked for every shard of every known
    /// namespace so the per-shard composition hydrators restart too
    /// (their in-memory registry has the same volatile-on-restart
    /// problem; `HydratorRegistry::register` is idempotent and
    /// concurrency-safe).
    ///
    /// Returns the number of namespaces enumerated. If the local
    /// Raft hasn't finished replaying its persisted log yet (e.g.
    /// leader election still in flight on a full-cluster restart),
    /// the enumeration is small or empty — that's fine, the now-
    /// attached apply hook covers everything the replay applies
    /// later.
    pub async fn rehydrate_gateway_namespaces(
        &self,
        registrar: &dyn NamespaceRegistrar,
        mut register_shard: impl FnMut(ShardId),
    ) -> usize {
        let snap = self.state.snapshot().await;
        for (ns_id, ns) in &snap.namespaces {
            // PR #232: the state-machine record carries the full
            // creation-time fidelity, so the drain pass restores the
            // creator's tier policy / size-band pools, not defaults.
            registrar.register_namespace(ns_id, ns.tenant_id, &ns.fidelity);
            for shard in &ns.shards {
                register_shard(shard.shard_id);
            }
        }
        for merged in snap.merged_shards.values() {
            register_shard(merged.record.shard_id);
        }
        self.state.for_each_prepared(&mut register_shard).await;
        snap.namespaces.len()
    }

    /// Dispatch a control-plane apply hook for a single command.
    /// Called from the state machine's `apply` method on every
    /// node (not just the leader) so cluster-wide side effects
    /// happen deterministically with consensus.
    pub(crate) fn dispatch_hook(hook: &dyn ApplyHook, cmd: &ControlCommand) {
        match cmd {
            ControlCommand::CreateNamespace {
                namespace_id,
                tenant_id,
                shards,
                fidelity,
            }
            | ControlCommand::MakeNamespace {
                namespace_id,
                tenant_id,
                shards,
                fidelity,
                ..
            } => {
                for s in shards {
                    hook.on_shard_members(s.shard_id, &s.members);
                }
                let ids: Vec<_> = shards.iter().map(|s| s.shard_id).collect();
                hook.on_create_shards(*tenant_id, &ids);
                for s in shards {
                    hook.on_create_namespace(namespace_id, *tenant_id, s.shard_id, s.leader_node);
                }
                // GH #192: gateway-side namespace registration —
                // once per command, after the per-shard Raft groups
                // are registered. Fires on live submit AND on log
                // replay at restart, which is what re-populates the
                // gateway's volatile namespace map without an
                // operator re-running namespace-create. PR #232: the
                // command's full fidelity rides along so the
                // registration is policy-exact on every path.
                hook.on_namespace_applied(namespace_id, *tenant_id, fidelity);
            }
            ControlCommand::PrepareSplit {
                source_shard_id,
                new_shard_id,
                new_members,
                ..
            } => {
                hook.on_shard_members(*new_shard_id, new_members);
                hook.on_prepare_split(*source_shard_id, *new_shard_id);
            }
            ControlCommand::RecordSplit { new_shard_id, .. } => {
                hook.on_record_split(*new_shard_id);
            }
            ControlCommand::AbandonSplit { new_shard_id, .. } => {
                hook.on_abandon_split(*new_shard_id);
            }
            ControlCommand::CloseMerged { shard_id, left } => {
                hook.on_close_merged(*shard_id, left);
            }
            // ADR-049 catalog mutations don't drive per-node side
            // effects via the apply hook. The catalog read side
            // (`ControlStateMachine::catalog()`) is consumed
            // directly by the resolver + admin RPC at boot.
            //
            // An evicted node stays in the draining set, so the shard
            // store's exclusions are already in place.
            ControlCommand::UpsertNodeInventory { .. }
            | ControlCommand::SetPlacementPolicy { .. }
            | ControlCommand::SetWorkloadParams { .. }
            | ControlCommand::SetNodeEvicted { .. }
            // D28e: the state machine itself tells the reclaim fence.
            | ControlCommand::SetRetentionHold { .. }
            | ControlCommand::ReleaseRetentionHold { .. }
            | ControlCommand::RecordAccessRequest { .. }
            | ControlCommand::AnswerAccessRequest { .. }
            | ControlCommand::SetClusterProfile { .. }
            // Both shards stay open on every node, the lower one until `CloseMerged`.
            | ControlCommand::PrepareMerge { .. }
            | ControlCommand::RecordMerge { .. }
            | ControlCommand::AbandonMerge { .. }
            // S3 is to ask the state machine at every request (ADR-058 D5).
            | ControlCommand::RecordAccessKey { .. }
            | ControlCommand::RevokeAccessKey { .. }
            // The gateway asks the state machine at every request (ADR-059 D7).
            | ControlCommand::SetNamespaceRights { .. }
            | ControlCommand::SetTenantRights { .. }
            | ControlCommand::SetTenantProviders { .. }
            | ControlCommand::SetTenantServices { .. }
            // The drain driver asks the state machine at every tick.
            | ControlCommand::ProposeForcedRemoval { .. }
            | ControlCommand::AnswerForcedRemoval { .. }
            // Every edge asks the state machine at every request (I-NG7).
            | ControlCommand::SetOperationRecords { .. }
            // The gateway asks the state machine at every read (I-K9).
            | ControlCommand::SetLongestPin { .. }
            // At every write (I-K14, I-T2).
            | ControlCommand::SetCompression { .. }
            | ControlCommand::SetCryptoBoundary { .. }
            | ControlCommand::SetQuota { .. }
            // The leader looks each minute.
            | ControlCommand::SetSplitsByItself { .. }
            | ControlCommand::SetMergesByItself { .. }
            | ControlCommand::KeepShards { .. }
            | ControlCommand::SetShardBounds { .. }
            | ControlCommand::SetCachePolicy { .. }
            // At every fetch of a tenant's keys.
            | ControlCommand::RecordKeyShare { .. }
            // The advisory service looks at what holds with each call and hint.
            | ControlCommand::SetAdvisoryPolicy { .. }
            // The leader asks the state machine each hour.
            | ControlCommand::RecordKeyCount { .. }
            | ControlCommand::RecordTenantTags { .. }
            | ControlCommand::CreateOrganization { .. }
            | ControlCommand::SetReadStaleness { .. }
            // The state machine tells the hook all of it.
            | ControlCommand::SetMaintenance { .. } => {}
            ControlCommand::SetNodeDraining { node_id, draining } => {
                hook.on_node_draining(*node_id, *draining);
            }
        }
    }
}

#[cfg(test)]
impl OpenRaftControlStore {
    /// This store once its node leads the group. A test that writes before
    /// the first election is refused.
    pub(crate) async fn elected(self) -> Self {
        let waiting = self.raft().wait(Some(std::time::Duration::from_secs(30)));
        let leads = waiting.metrics(|m| m.current_leader == Some(m.id), "elected");
        leads.await.expect("this node leads");
        self
    }
}

#[cfg(test)]
mod tests {

    /// D39d: the leader's address is not for whoever asked, nor for a tenant's trail.
    #[test]
    fn who_leads_is_told_without_an_address() {
        use openraft::errors::{ClientWriteError, ForwardToLeader, RaftError};
        let of = |leader_id| {
            let node = kiseki_raft::KisekiNode::new("10.0.0.7:9300");
            let to = ForwardToLeader {
                leader_id,
                leader_node: Some(node),
            };
            not_written(RaftError::APIError(ClientWriteError::ForwardToLeader(to))).to_string()
        };
        let told = "control client_write: has to forward request to: ";
        assert_eq!(of(Some(2)), format!("{told}node 2"));
        assert_eq!(of(None), format!("{told}nobody yet"));
    }

    /// D28e: the fence opens only when this node has applied through a
    /// commit point of the current leader's term.
    #[test]
    fn caught_up_needs_a_leader_a_current_term_commit_and_its_apply() {
        let f = OpenRaftControlStore::caught_up_with_leader;
        assert!(f(true, 5, Some((5, 10)), Some(10)));
        assert!(f(true, 5, Some((5, 10)), Some(12)));
        assert!(!f(true, 5, Some((5, 10)), Some(9)), "behind commit");
        assert!(
            !f(true, 5, Some((4, 10)), Some(10)),
            "commit from an old term"
        );
        assert!(!f(false, 5, Some((5, 10)), Some(10)), "no leader");
        assert!(!f(true, 5, None, Some(10)), "nothing committed");
        assert!(!f(true, 5, Some((5, 10)), None), "nothing applied");
    }

    /// ADR-038 / D28l: a drain recalls exactly the layouts naming the
    /// draining node's DS, and an unknown node recalls nothing.
    #[test]
    fn a_drain_recalls_the_layouts_naming_the_node() {
        use kiseki_gateway::pnfs::{LayoutIoMode, MdsLayoutConfig, MdsLayoutManager, PnfsFhMacKey};

        let addrs = ["10.0.0.1:2052", "10.0.0.2:2052", "10.0.0.3:2052"];
        let mgr = Arc::new(MdsLayoutManager::new(
            PnfsFhMacKey::from_bytes([7; 32]),
            MdsLayoutConfig {
                storage_ds_addrs: addrs.iter().map(|a| (*a).to_owned()).collect(),
                ..Default::default()
            },
        ));
        let comp = kiseki_common::ids::CompositionId(Uuid::from_u128(9));
        let _ = mgr.layout_get(
            OrgId(Uuid::from_u128(1)),
            kiseki_common::ids::NamespaceId(Uuid::from_u128(2)),
            comp,
            0,
            3 * 1_048_576,
            LayoutIoMode::Read,
            1_000,
        );
        let recall = PnfsDrainRecall::new(
            Arc::clone(&mgr),
            ClusterNodes::new(crate::cluster_nodes::with(
                (1..=3).zip(addrs.iter().map(|a| (*a).to_owned())),
                |at, addr| at.ds = Some(addr),
            )),
        );
        assert_eq!(recall.on_drain(9, 2_000), 0, "unknown node recalls nothing");
        // Through the production apply hook: a replicated drain of node 2
        // recalls the layout striped over it; a cancel recalls nothing more.
        let mut peers = BTreeMap::new();
        peers.insert(1u64, "127.0.0.1:1".to_owned());
        let raft_store = Arc::new(kiseki_log::RaftShardStore::new(1, peers, None));
        let hook = ShardStoreApplyHook::new(Arc::clone(&raft_store), 1);
        hook.attach_pnfs_recall(recall);
        let drain = |draining| ControlCommand::SetNodeDraining {
            node_id: NodeId(2),
            draining,
        };
        OpenRaftControlStore::dispatch_hook(&hook, &drain(true));
        assert_eq!(
            mgr.recall_log().len(),
            1,
            "the drain recalled the layout over node 2"
        );
        OpenRaftControlStore::dispatch_hook(&hook, &drain(false));
        assert_eq!(mgr.recall_log().len(), 1, "a cancel recalls nothing");
        // ...and, once cancelled, node 2's DS is back in new layouts
        // (ADR-038: only a draining node is excluded).
        let after = mgr.layout_get(
            OrgId(Uuid::from_u128(1)),
            kiseki_common::ids::NamespaceId(Uuid::from_u128(2)),
            kiseki_common::ids::CompositionId(Uuid::from_u128(10)),
            0,
            1_048_576,
            LayoutIoMode::Read,
            3_000,
        );
        assert!(
            after.stripes.iter().any(|s| s.ds_addr == addrs[1]),
            "a cancelled drain still kept the DS out of new layouts"
        );
    }

    fn three_ds_manager(
        addrs: &[&str; 3],
    ) -> (Arc<kiseki_gateway::pnfs::MdsLayoutManager>, PnfsDrainRecall) {
        use kiseki_gateway::pnfs::{MdsLayoutConfig, MdsLayoutManager, PnfsFhMacKey};
        let mgr = Arc::new(MdsLayoutManager::new(
            PnfsFhMacKey::from_bytes([7; 32]),
            MdsLayoutConfig {
                storage_ds_addrs: addrs.iter().map(|a| (*a).to_owned()).collect(),
                ..Default::default()
            },
        ));
        let recall = PnfsDrainRecall::new(
            Arc::clone(&mgr),
            ClusterNodes::new(crate::cluster_nodes::with(
                (1..=3).zip(addrs.iter().map(|a| (*a).to_owned())),
                |at, addr| at.ds = Some(addr),
            )),
        );
        (mgr, recall)
    }

    /// A drain finds the layouts of a node by where its data server is now.
    #[test]
    fn a_drain_of_a_node_that_came_later_recalls_its_layouts() {
        use kiseki_gateway::pnfs::LayoutIoMode;
        let addrs = ["10.0.0.1:2052", "10.0.0.2:2052", "10.0.0.3:2052"];
        let (mgr, recall) = three_ds_manager(&addrs);
        let two = |at: [&str; 2]| {
            let at = (1..).zip(at.map(str::to_owned));
            crate::cluster_nodes::with(at, |at, addr| at.ds = Some(addr))
        };
        recall.nodes.replace(two(["10.0.0.1:2052", "10.9.9.9:1"]));
        let _ = mgr.layout_get(
            OrgId(Uuid::from_u128(1)),
            kiseki_common::ids::NamespaceId(Uuid::from_u128(2)),
            kiseki_common::ids::CompositionId(Uuid::from_u128(13)),
            0,
            3 * 1_048_576,
            LayoutIoMode::Read,
            1_000,
        );
        assert_eq!(recall.on_drain(2, 2_000), 0, "no layout names its address");
        assert_eq!(recall.on_drain(3, 2_000), 0, "there is no node 3");
        recall
            .nodes
            .replace(two(["10.0.0.1:2052", "10.0.0.2:2052"]));
        assert_eq!(recall.on_drain(2, 2_000), 1);
    }

    /// I-PN6: a drain learned by snapshot install, or applied before the
    /// layout manager was attached, reaches new layouts like a live one.
    #[test]
    fn a_drain_by_snapshot_or_before_attach_reaches_new_layouts() {
        use kiseki_gateway::pnfs::LayoutIoMode;
        let addrs = ["10.0.0.1:2052", "10.0.0.2:2052", "10.0.0.3:2052"];
        let mut peers = BTreeMap::new();
        peers.insert(1u64, "127.0.0.1:1".to_owned());
        let raft_store = Arc::new(kiseki_log::RaftShardStore::new(1, peers, None));
        let hook = ShardStoreApplyHook::new(Arc::clone(&raft_store), 1);
        let (mgr, recall) = three_ds_manager(&addrs);
        hook.attach_pnfs_recall(recall);

        // Snapshot install: the draining set arrives whole. Node 3 is in
        // it, so its DS leaves new layouts; node 2 is not, so it stays in.
        hook.on_draining_nodes(&[NodeId(3)].into_iter().collect());
        let snap = mgr.layout_get(
            OrgId(Uuid::from_u128(1)),
            kiseki_common::ids::NamespaceId(Uuid::from_u128(2)),
            kiseki_common::ids::CompositionId(Uuid::from_u128(11)),
            0,
            1_048_576,
            LayoutIoMode::Read,
            4_000,
        );
        let named: Vec<&str> = snap.stripes.iter().map(|s| s.ds_addr.as_str()).collect();
        assert_eq!(
            named,
            vec![addrs[0], addrs[1]],
            "a drain learned by snapshot did not reach new layouts"
        );

        // Boot order: the drain applied before the layout manager was
        // attached is still honoured.
        let mut peers = BTreeMap::new();
        peers.insert(1u64, "127.0.0.1:1".to_owned());
        let raft_store = Arc::new(kiseki_log::RaftShardStore::new(1, peers, None));
        raft_store.set_node_draining(1, true);
        let late_hook = ShardStoreApplyHook::new(Arc::clone(&raft_store), 1);
        let (late_mgr, late_recall) = three_ds_manager(&addrs);
        late_hook.attach_pnfs_recall(late_recall);
        let boot = late_mgr.layout_get(
            OrgId(Uuid::from_u128(1)),
            kiseki_common::ids::NamespaceId(Uuid::from_u128(2)),
            kiseki_common::ids::CompositionId(Uuid::from_u128(12)),
            0,
            1_048_576,
            LayoutIoMode::Read,
            5_000,
        );
        assert!(
            boot.stripes.iter().all(|s| s.ds_addr != addrs[0]),
            "a drain applied before the attach was missed"
        );
    }

    /// ADR-042 §16.1 phase 6 / I-NG14: this node's replicated drain puts
    /// its leases into drain mode; a cancel lifts it; another
    /// node's drain leaves them alone; and a drain applied before they
    /// were attached is not missed.
    #[test]
    fn this_nodes_drain_reaches_its_leases() {
        use kiseki_gateway::native::lease_drain::LeaseDrain;
        let mut peers = BTreeMap::new();
        peers.insert(1u64, "127.0.0.1:1".to_owned());
        let raft_store = Arc::new(kiseki_log::RaftShardStore::new(1, peers, None));
        let hook = ShardStoreApplyHook::new(Arc::clone(&raft_store), 1);
        let leases = Arc::new(LeaseDrain::default());
        hook.attach_lease_drain(Arc::clone(&leases));
        let drain = |node, draining| ControlCommand::SetNodeDraining {
            node_id: NodeId(node),
            draining,
        };

        OpenRaftControlStore::dispatch_hook(&hook, &drain(2, true));
        assert!(
            leases.left().is_none(),
            "another node's drain reached this node's leases"
        );
        OpenRaftControlStore::dispatch_hook(&hook, &drain(1, true));
        assert!(
            leases.left().is_some(),
            "this node's drain did not reach its leases"
        );
        OpenRaftControlStore::dispatch_hook(&hook, &drain(1, false));
        assert!(
            leases.left().is_none(),
            "a cancelled drain still refused leases"
        );

        // Boot order: the drain applied before the store was attached.
        let mut peers = BTreeMap::new();
        peers.insert(1u64, "127.0.0.1:1".to_owned());
        let raft_store = Arc::new(kiseki_log::RaftShardStore::new(1, peers, None));
        raft_store.set_node_draining(1, true);
        let hook = ShardStoreApplyHook::new(Arc::clone(&raft_store), 1);
        let late = Arc::new(LeaseDrain::default());
        hook.attach_lease_drain(Arc::clone(&late));
        assert!(
            late.left().is_some(),
            "a drain applied before the attach was missed"
        );
    }
    use super::*;
    use kiseki_common::ids::OrgId;
    use uuid::Uuid;

    /// D41 review F1, through the real apply loop: a rejected `RecordSplit`
    /// fires no hook, so it cannot overwrite a shard's voters or create a
    /// group. An accepted split fires both, once.
    #[tokio::test]
    async fn a_rejected_split_fires_no_apply_hook() {
        #[derive(Default)]
        struct Recording {
            calls: std::sync::Mutex<Vec<String>>,
            map: Arc<kiseki_control::shard_topology::NamespaceShardMapStore>,
        }
        impl ApplyHook for Recording {
            fn on_shard_members(&self, shard_id: ShardId, _: &[NodeId]) {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("members {:?}", shard_id.0));
            }
            fn on_create_namespace(&self, _: &str, _: OrgId, _: ShardId, _: NodeId) {}
            fn on_prepare_split(&self, _: ShardId, new: ShardId) {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("split {:?}", new.0));
            }
            fn on_record_split(&self, new: ShardId) {
                let map = self.map.get("ns", OrgId(Uuid::nil())).unwrap();
                let call = format!("record {:x}, {} mapped", new.0.as_u128(), map.shards.len());
                self.calls.lock().unwrap().push(call);
            }
        }
        let listener = kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
        let registry = listener.registry();
        let mut peers = BTreeMap::new();
        peers.insert(1, "127.0.0.1:1".to_owned());
        let hook = Arc::new(Recording::default());
        let store = OpenRaftControlStore::new(
            1,
            &peers,
            None,
            &registry,
            Arc::clone(&hook) as Arc<dyn ApplyHook>,
            true,
            None,
            Some(Arc::clone(&hook.map)),
            None,
        )
        .await
        .expect("control store init")
        .elected()
        .await;
        let root_mid = kiseki_log::auto_split::compute_midpoint(&[0u8; 32], &[0xFFu8; 32]).unwrap();
        let source = ShardId(Uuid::from_u128(5));
        store
            .submit(ControlCommand::CreateNamespace {
                namespace_id: "ns".into(),
                tenant_id: OrgId(Uuid::nil()),
                shards: vec![super::super::commands::ShardRecord {
                    shard_id: source,
                    range_start: [0u8; 32],
                    range_end: [0xFFu8; 32],
                    leader_node: NodeId(1),
                    members: vec![],
                }],
                fidelity: NamespaceFidelity::default(),
            })
            .await
            .expect("committed");
        hook.calls.lock().unwrap().clear();
        let split = |new: u128, midpoint: [u8; 32]| ControlCommand::PrepareSplit {
            namespace_id: "ns".into(),
            source_shard_id: source,
            new_shard_id: ShardId(Uuid::from_u128(new)),
            midpoint,
            new_leader: NodeId(1),
            new_members: vec![NodeId(1)],
        };
        // Rejected: not the midpoint; and a new id equal to the source.
        let mut wrong = root_mid;
        wrong[31] ^= 1;
        for cmd in [split(7, wrong), split(5, root_mid)] {
            let r = store.submit(cmd).await.expect("committed");
            assert!(matches!(r, ControlResponse::SplitRejected { .. }), "{r}");
        }
        assert!(hook.calls.lock().unwrap().is_empty(), "{:?}", hook.calls);
        // Accepted, then an exact retry: the hook fires once.
        store.submit(split(7, root_mid)).await.expect("committed");
        store.submit(split(7, root_mid)).await.expect("committed");
        assert_eq!(hook.calls.lock().unwrap().len(), 2, "{:?}", hook.calls);
        // The gateway's map names the new shard only once the hook returns.
        let prepared = store
            .state()
            .prepared_split(source)
            .await
            .expect("reserved");
        store.submit(prepared.record()).await.expect("committed");
        let last = hook.calls.lock().unwrap().pop();
        assert_eq!(last.as_deref(), Some("record 7, 1 mapped"));
        let map = hook.map.get("ns", OrgId(Uuid::nil())).unwrap();
        assert_eq!(map.shards.len(), 2);
        // The new shard is polled from a node's start on, too.
        let mut shards = Vec::new();
        let registrar = RecordingRegistrar::default();
        let registered = store.rehydrate_gateway_namespaces(&registrar, |s| shards.push(s));
        assert_eq!(registered.await, 1);
        assert_eq!(shards, [source, ShardId(Uuid::from_u128(7))]);
    }

    /// While a hook waits, the other tasks of its worker go on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_hook_that_waits_does_not_hold_up_its_worker() {
        struct Waits(std::sync::Mutex<std::sync::mpsc::Receiver<()>>);
        impl ApplyHook for Waits {
            fn on_create_namespace(&self, _: &str, _: OrgId, _: ShardId, _: NodeId) {
                let soon = std::time::Duration::from_secs(20);
                let told = self.0.lock().unwrap().recv_timeout(soon);
                told.expect("the other task ran");
            }
        }
        let (tell, told) = std::sync::mpsc::channel();
        let listener = kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
        let registry = listener.registry();
        let peers = BTreeMap::from([(1, "127.0.0.1:1".to_owned())]);
        let hook = Arc::new(Waits(std::sync::Mutex::new(told)));
        let store =
            OpenRaftControlStore::new(1, &peers, None, &registry, hook, true, None, None, None);
        let store = Arc::new(store.await.expect("control store").elected().await);
        let submits = Arc::clone(&store);
        let submit = async move {
            submits
                .submit(two_shard_create("ns", OrgId(Uuid::nil())))
                .await
        };
        let submit = tokio::spawn(submit);
        // On the one worker, once the hook waits there.
        tokio::spawn(async move {
            for _ in 0..2 {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                tell.send(()).unwrap();
            }
        });
        submit.await.unwrap().expect("applied");
        let applied = store.raft().wait(Some(std::time::Duration::from_secs(20)));
        let last = store.state().inner.read().await.last_applied_log;
        let applied = applied.metrics(|m| m.last_applied >= last, "applied").await;
        applied.expect("the hook came back");
    }

    /// The control plane's log does not wait while a split's shard is opened.
    /// Once the split is recorded the shard is there, and one that was given up
    /// is closed, in whatever hurry both come.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_splits_shard_is_opened_apart_from_the_log() {
        let dir = tempfile::tempdir().expect("dir");
        let peers = BTreeMap::new();
        let shards = kiseki_log::RaftShardStore::new(1, peers, Some(dir.path().to_path_buf()));
        let shards = Arc::new(shards);
        let hook = ShardStoreApplyHook::new(Arc::clone(&shards), 1);
        let id = |n| ShardId(Uuid::from_u128(n));
        hook.on_create_namespace("ns", OrgId(Uuid::nil()), id(1), NodeId(1));
        assert!(shards.has_shard(id(1)));

        hook.on_prepare_split(id(1), id(2));
        // Its databases are made on disk, which takes many times longer.
        assert!(!shards.has_shard(id(2)), "the log waited for the shard");
        // A shard that is split off a shard that is not open yet.
        hook.on_prepare_split(id(2), id(3));
        hook.on_prepare_split(id(1), id(4));
        hook.on_abandon_split(id(4));
        hook.on_record_split(id(3));
        assert!(shards.has_shard(id(2)) && shards.has_shard(id(3)));
        hook.on_prepare_split(id(1), id(5));
        hook.on_record_split(id(5));
        assert!(!shards.has_shard(id(4)), "it was given up");
        // Its runtime must not end in async code.
        std::mem::forget(shards);
    }

    /// ADR-033 §1a: the log waits until all of them are open, so they are opened side by side.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_shards_of_a_namespace_are_opened_side_by_side() {
        let dir = tempfile::tempdir().expect("dir");
        let here = Some(dir.path().to_path_buf());
        let shards = Arc::new(kiseki_log::RaftShardStore::new(1, BTreeMap::new(), here));
        let hook = ShardStoreApplyHook::new(Arc::clone(&shards), 1);
        let id = |n| ShardId(Uuid::from_u128(n));
        let tenant = OrgId(Uuid::from_u128(7));
        hook.on_create_shards(tenant, &[id(1)]);
        assert!(!shards.has_shard(id(1)), "one alone is opened as before");
        let some: Vec<ShardId> = (1..=5).map(id).collect();
        hook.on_create_shards(tenant, &some);
        for id in some {
            assert!(shards.has_shard(id));
            assert_eq!(shards.shard_tenant(id), Some(tenant));
        }
        // Its runtime must not end in async code.
        std::mem::forget(shards);
    }

    /// Each waits until the others are there too.
    #[test]
    fn so_many_are_done_at_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let all: Vec<usize> = (0..2 * AT_ONCE).collect();
        let (inside, most, done) = <(AtomicUsize, AtomicUsize, AtomicUsize)>::default();
        side_by_side(&all, |_| {
            most.fetch_max(inside.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while most.load(Ordering::SeqCst) < AT_ONCE && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
            assert_eq!(most.load(Ordering::SeqCst), AT_ONCE);
            inside.fetch_sub(1, Ordering::SeqCst);
            done.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!((most.into_inner(), done.into_inner()), (AT_ONCE, all.len()));
        side_by_side(&all[..0], |_| panic!("there is none"));
    }

    /// Single-node smoke: create namespace via Raft, observe it in
    /// the state machine after submit returns.
    #[tokio::test]
    async fn single_node_create_namespace_round_trips() {
        let listener = kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
        let registry = listener.registry();
        let mut peers = BTreeMap::new();
        peers.insert(1, "127.0.0.1:1".to_owned());
        let store = OpenRaftControlStore::new(
            1,
            &peers,
            None,
            &registry,
            Arc::new(NoopApplyHook),
            true,
            None,
            None,
            None,
        )
        .await
        .expect("control store init")
        .elected()
        .await;
        let ns_id = "ns-test".to_owned();
        let cmd = ControlCommand::CreateNamespace {
            namespace_id: ns_id.clone(),
            tenant_id: OrgId(Uuid::from_u128(1)),
            shards: vec![super::super::commands::ShardRecord {
                shard_id: ShardId(Uuid::from_u128(1)),
                range_start: [0u8; 32],
                range_end: [0xFFu8; 32],
                leader_node: NodeId(1),
                members: vec![],
            }],
            fidelity: NamespaceFidelity::default(),
        };
        let resp = store.submit(cmd).await.expect("submit ok");
        assert!(matches!(
            resp,
            ControlResponse::NamespaceCreated { shard_count: 1 },
        ));
        let snap = store.state().snapshot().await;
        assert!(snap.namespaces.contains_key(&ns_id));
        assert_eq!(snap.namespaces[&ns_id].shards.len(), 1);
    }

    use super::super::commands::NamespaceFidelity;

    /// A non-default fidelity (tier policy + inline pool) so tests
    /// can assert the full creation-time policy survives every
    /// registration path (PR #232).
    fn gold_tier_fidelity() -> NamespaceFidelity {
        NamespaceFidelity {
            tier_policy: vec![kiseki_composition::namespace::TierQuota {
                tier: "fast".to_owned(),
                quota_bytes: 4096,
            }],
            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools {
                inline: Some("fast".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Recording `NamespaceRegistrar` — captures every
    /// `register_namespace` call (including the carried fidelity)
    /// for assertions.
    #[derive(Default)]
    struct RecordingRegistrar {
        calls: std::sync::Mutex<Vec<(String, OrgId, NamespaceFidelity)>>,
    }

    impl NamespaceRegistrar for RecordingRegistrar {
        fn register_namespace(
            &self,
            namespace_id: &str,
            tenant_id: OrgId,
            fidelity: &NamespaceFidelity,
        ) {
            self.calls
                .lock()
                .unwrap()
                .push((namespace_id.to_owned(), tenant_id, fidelity.clone()));
        }
    }

    /// Recording `ApplyHook` — captures per-shard creates and
    /// per-command namespace registrations.
    #[derive(Default)]
    struct RecordingHook {
        creates: std::sync::Mutex<Vec<(String, ShardId)>>,
        together: std::sync::Mutex<Vec<Vec<ShardId>>>,
        namespaces: std::sync::Mutex<Vec<(String, OrgId, NamespaceFidelity)>>,
    }

    impl ApplyHook for RecordingHook {
        fn on_create_shards(&self, _t: OrgId, shards: &[ShardId]) {
            assert!(self.creates.lock().unwrap().is_empty(), "before each alone");
            self.together.lock().unwrap().push(shards.to_vec());
        }
        fn on_create_namespace(&self, ns: &str, _t: OrgId, shard_id: ShardId, _l: NodeId) {
            self.creates.lock().unwrap().push((ns.to_owned(), shard_id));
        }
        fn on_namespace_applied(&self, ns: &str, tenant_id: OrgId, fidelity: &NamespaceFidelity) {
            self.namespaces
                .lock()
                .unwrap()
                .push((ns.to_owned(), tenant_id, fidelity.clone()));
        }
    }

    fn two_shard_create(ns_id: &str, tenant: OrgId) -> ControlCommand {
        ControlCommand::CreateNamespace {
            namespace_id: ns_id.to_owned(),
            tenant_id: tenant,
            shards: vec![
                super::super::commands::ShardRecord {
                    shard_id: ShardId(Uuid::from_u128(0x10)),
                    range_start: [0u8; 32],
                    range_end: [0x7Fu8; 32],
                    leader_node: NodeId(1),
                    members: vec![],
                },
                super::super::commands::ShardRecord {
                    shard_id: ShardId(Uuid::from_u128(0x11)),
                    range_start: [0x80u8; 32],
                    range_end: [0xFFu8; 32],
                    leader_node: NodeId(2),
                    members: vec![],
                },
            ],
            fidelity: gold_tier_fidelity(),
        }
    }

    /// GH #192: `dispatch_hook` must fire `on_namespace_applied`
    /// exactly once per `CreateNamespace` command (the gateway-side
    /// registration), in addition to one `on_create_namespace` per
    /// shard (the per-shard Raft group registration).
    #[test]
    fn dispatch_hook_fires_namespace_applied_once_per_create() {
        let hook = RecordingHook::default();
        let tenant = OrgId(Uuid::from_u128(7));
        let cmd = two_shard_create("ns-192", tenant);
        OpenRaftControlStore::dispatch_hook(&hook, &cmd);
        assert_eq!(
            hook.creates.lock().unwrap().len(),
            2,
            "one on_create_namespace per shard",
        );
        let both = vec![0x10, 0x11].into_iter();
        let both: Vec<_> = both.map(|n| ShardId(Uuid::from_u128(n))).collect();
        assert_eq!(*hook.together.lock().unwrap(), [both], "side by side");
        let namespaces = hook.namespaces.lock().unwrap();
        assert_eq!(
            namespaces.as_slice(),
            &[("ns-192".to_owned(), tenant, gold_tier_fidelity())],
            "exactly one on_namespace_applied per CreateNamespace command, \
             carrying the command's full fidelity (PR #232)",
        );
    }

    /// GH #192 regression (the restart bug): control-plane log
    /// replay at boot fires apply hooks BEFORE the gateway exists —
    /// the registrar is not attached yet, so those applies register
    /// nothing gateway-side. The explicit boot drain pass
    /// (`rehydrate_gateway_namespaces`) must recover every namespace
    /// (and every shard, for hydrator re-registration) from the
    /// state machine's current set.
    #[tokio::test]
    async fn rehydration_pass_recovers_namespaces_applied_before_registrar_attach() {
        let listener = kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
        let registry = listener.registry();
        let mut peers = BTreeMap::new();
        peers.insert(1, "127.0.0.1:1".to_owned());
        // NoopApplyHook stands in for the pre-attach window: the
        // production hook's registrar OnceLock is empty during boot
        // replay, so the apply is a gateway-side no-op exactly like
        // this.
        let store = OpenRaftControlStore::new(
            1,
            &peers,
            None,
            &registry,
            Arc::new(NoopApplyHook),
            true,
            None,
            None,
            None,
        )
        .await
        .expect("control store init")
        .elected()
        .await;

        let tenant = OrgId(Uuid::from_u128(0xBEEF));
        let ns_id = "6658810a-0000-0000-0000-000000000192";
        store
            .submit(two_shard_create(ns_id, tenant))
            .await
            .expect("submit ok");

        // Boot drain pass: attach-then-drain. The registrar sees the
        // namespace that was applied while nothing was attached, and
        // the shard callback sees every shard (hydrator re-registration).
        let recorder = RecordingRegistrar::default();
        let mut shards_seen: Vec<ShardId> = Vec::new();
        let n = store
            .rehydrate_gateway_namespaces(&recorder, |sid| shards_seen.push(sid))
            .await;
        assert_eq!(n, 1, "one namespace enumerated");
        // PR #232: the drain pass restores the creation-time fidelity
        // (tier policy + size-band pools), not defaults — this is the
        // restart-replay path that previously re-registered with
        // defaults-only.
        assert_eq!(
            recorder.calls.lock().unwrap().as_slice(),
            &[(ns_id.to_owned(), tenant, gold_tier_fidelity())],
        );
        shards_seen.sort_by_key(|s| s.0);
        assert_eq!(
            shards_seen,
            vec![
                ShardId(Uuid::from_u128(0x10)),
                ShardId(Uuid::from_u128(0x11)),
            ],
            "every shard of the namespace is re-offered to the hydrator registry",
        );

        // Idempotency of the drain: a second pass re-offers the same
        // set (the production registrar / hydrator registry no-op on
        // already-registered entries).
        let n2 = store.rehydrate_gateway_namespaces(&recorder, |_| {}).await;
        assert_eq!(n2, 1);
    }

    /// GH #192 (hydrator half), regression: a shard applied while the
    /// hydrator registry is unattached is NOT registered, so the
    /// runtime's drain pass must run AFTER the attach.
    ///
    /// This is the window `runtime.rs`'s post-attach drain exists to
    /// close. The pre-attach pass only snapshots the shard set, so an
    /// apply landing after that snapshot and before the attach is in
    /// neither — the shard's Raft group exists locally with no
    /// hydrator poll loop until the next restart.
    ///
    /// Scope note, so this is not over-read: this pins the
    /// *mechanism* (an unattached registry registers nothing, and a
    /// later drain recovers the shard). It does **not** pin the
    /// runtime's attach/drain ORDER, which has no unit-test seam —
    /// `run_main` is a single function and the ordering lives inside
    /// it. If someone deletes the post-attach drain, this test stays
    /// green. The comment at the pre-attach pass is the only other
    /// guard.
    #[tokio::test]
    async fn shard_applied_before_hydrator_attach_needs_a_post_attach_drain() {
        let listener = kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
        let registry = listener.registry();
        let mut peers = BTreeMap::new();
        peers.insert(1, "127.0.0.1:1".to_owned());
        let store = OpenRaftControlStore::new(
            1,
            &peers,
            None,
            &registry,
            Arc::new(NoopApplyHook),
            true,
            None,
            None,
            None,
        )
        .await
        .expect("control store init")
        .elected()
        .await;

        let tenant = OrgId(Uuid::from_u128(0xFEED));
        let ns_id = "6658810a-0000-0000-0000-000000000193";

        // The apply lands with nothing attached — the pre-attach
        // window. Nothing observes the shards at this point.
        store
            .submit(two_shard_create(ns_id, tenant))
            .await
            .expect("submit ok");

        // A pass taken at this instant is what the pre-attach snapshot
        // sees. It DOES see this namespace, because the apply already
        // landed — the bug is about applies that land after it.
        let recorder = RecordingRegistrar::default();
        let mut snapshot: Vec<ShardId> = Vec::new();
        store
            .rehydrate_gateway_namespaces(&recorder, |sid| snapshot.push(sid))
            .await;
        snapshot.sort_by_key(|s| s.0);

        // Now a SECOND namespace applies — standing in for one that
        // lands during the inline rebuild, after the snapshot above.
        let late_ns = "6658810a-0000-0000-0000-000000000194";
        store
            .submit(two_shard_create(late_ns, tenant))
            .await
            .expect("submit ok");

        // The snapshot cannot retroactively contain it. This is the
        // whole defect: a boot that only ran the pre-attach pass would
        // never register these shards.
        let mut after: Vec<ShardId> = Vec::new();
        store
            .rehydrate_gateway_namespaces(&recorder, |sid| after.push(sid))
            .await;
        after.sort_by_key(|s| s.0);
        assert!(
            after.len() > snapshot.len(),
            "a later drain must see shards the earlier snapshot missed: \
             snapshot={snapshot:?} after={after:?}",
        );
        for sid in &snapshot {
            assert!(
                after.contains(sid),
                "the later drain must be a superset — {sid:?} went missing",
            );
        }
    }

    /// GH #192: the production apply hook forwards
    /// `on_namespace_applied` to the registrar once attached, and
    /// safely skips (no panic) before attachment.
    #[test]
    fn shard_store_apply_hook_forwards_namespace_applied_after_attach() {
        let mut peers = BTreeMap::new();
        peers.insert(1u64, "127.0.0.1:1".to_owned());
        let raft_store = Arc::new(kiseki_log::RaftShardStore::new(1, peers, None));
        let hook = ShardStoreApplyHook::new(Arc::clone(&raft_store), 1);

        let tenant = OrgId(Uuid::from_u128(3));
        // Pre-attach: must not panic, must not record anywhere.
        hook.on_namespace_applied("ns-pre-attach", tenant, &gold_tier_fidelity());

        let recorder = Arc::new(RecordingRegistrar::default());
        hook.attach_namespace_registrar(Arc::clone(&recorder) as Arc<dyn NamespaceRegistrar>);
        hook.on_namespace_applied("ns-post-attach", tenant, &gold_tier_fidelity());
        assert_eq!(
            recorder.calls.lock().unwrap().as_slice(),
            &[("ns-post-attach".to_owned(), tenant, gold_tier_fidelity())],
            "pre-attach call skipped; post-attach call forwarded with fidelity",
        );
    }

    /// Review of the I-C2b build (H1): the leader acks a control write once
    /// every voter has appended it, not applied it. Each follower must have
    /// closed its reclaim fence for the entry before it could ack, so when
    /// the write returns every follower's fence has noted the entry.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn every_follower_notes_an_acked_entry_before_acking_it() {
        let ports: Vec<u16> = (0..3)
            .map(|_| {
                std::net::TcpListener::bind("127.0.0.1:0")
                    .and_then(|l| l.local_addr())
                    .map(|a| a.port())
                    .expect("a free local port")
            })
            .collect();
        let peers: BTreeMap<u64, String> = ports
            .iter()
            .enumerate()
            .map(|(i, p)| ((i + 1) as u64, format!("127.0.0.1:{p}")))
            .collect();
        let mut stores = Vec::new();
        let mut fences = Vec::new();
        for (i, p) in ports.iter().enumerate() {
            let listener =
                kiseki_raft::tcp_transport::RaftRpcListener::new(format!("127.0.0.1:{p}"), None);
            let registry = listener.registry();
            tokio::spawn(async move {
                let _ = listener.run().await;
            });
            let fence = Arc::new(kiseki_chunk::ReclaimFence::new());
            fences.push(Arc::clone(&fence));
            stores.push(
                OpenRaftControlStore::new(
                    (i + 1) as u64,
                    &peers,
                    None,
                    &registry,
                    Arc::new(NoopApplyHook),
                    i == 0,
                    None,
                    None,
                    Some(fence),
                )
                .await
                .expect("control store init"),
            );
        }
        let cmd = |n: u128| ControlCommand::CreateNamespace {
            namespace_id: format!("ns-{n}"),
            tenant_id: OrgId(Uuid::from_u128(1)),
            shards: vec![super::super::commands::ShardRecord {
                shard_id: ShardId(Uuid::from_u128(n)),
                range_start: [0u8; 32],
                range_end: [0xFFu8; 32],
                leader_node: NodeId(1),
                members: vec![],
            }],
            fidelity: NamespaceFidelity::default(),
        };
        // Write through whichever node leads, once one is elected.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let leader = 'found: loop {
            for (i, s) in stores.iter().enumerate() {
                if s.submit_and_wait_for_voters(cmd(1), std::time::Duration::from_secs(10))
                    .await
                    .is_ok()
                {
                    break 'found i;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no leader accepted a write"
            );
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        };
        let index = stores[leader]
            .raft
            .metrics()
            .borrow_watched()
            .last_applied
            .as_ref()
            .map(RaftLogId::index)
            .expect("the leader applied the write");
        for (i, f) in fences.iter().enumerate() {
            if i != leader {
                assert!(
                    f.appended() >= index,
                    "follower {} acked entry {index} with its fence noting only {}",
                    i + 1,
                    f.appended()
                );
            }
        }
    }

    /// Re-review of the I-C2b fix (H1): after a restart the fence counts
    /// everything in the node's control log as appended, so an acked hold
    /// still unapplied there keeps it closed.
    #[tokio::test]
    async fn a_restarted_node_counts_its_whole_log_as_appended() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut peers = BTreeMap::new();
        peers.insert(1, "127.0.0.1:1".to_owned());
        let open = |fence: Arc<kiseki_chunk::ReclaimFence>| {
            let listener =
                kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
            let registry = listener.registry();
            let peers = peers.clone();
            let path = dir.path().to_path_buf();
            async move {
                OpenRaftControlStore::new(
                    1,
                    &peers,
                    Some(&path),
                    &registry,
                    Arc::new(NoopApplyHook),
                    true,
                    None,
                    None,
                    Some(fence),
                )
                .await
                .expect("control store init")
                .elected()
                .await
            }
        };
        let first = open(Arc::new(kiseki_chunk::ReclaimFence::new())).await;
        first
            .submit(ControlCommand::CreateNamespace {
                namespace_id: "ns-restart".to_owned(),
                tenant_id: OrgId(Uuid::from_u128(1)),
                shards: vec![super::super::commands::ShardRecord {
                    shard_id: ShardId(Uuid::from_u128(1)),
                    range_start: [0u8; 32],
                    range_end: [0xFFu8; 32],
                    leader_node: NodeId(1),
                    members: vec![],
                }],
                fidelity: NamespaceFidelity::default(),
            })
            .await
            .expect("submit");
        let last = first
            .raft
            .metrics()
            .borrow_watched()
            .last_log_index
            .expect("a log");
        first.raft.shutdown().await.expect("shutdown");
        drop(first);

        let fence = Arc::new(kiseki_chunk::ReclaimFence::new());
        let _second = open(Arc::clone(&fence)).await;
        assert!(
            fence.appended() >= last,
            "restarted with appended {} below its own log's last index {last}",
            fence.appended()
        );
    }

    /// openraft purges the log behind a snapshot. The control plane has to come
    /// back from the snapshot then, with the shards it had: before, it was
    /// never on disk, and the node did not boot.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::too_many_lines)] // one restart, checked for all it restores
    async fn a_restart_after_a_purge_brings_everything_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let peers = BTreeMap::from([(1, "127.0.0.1:1".to_owned())]);
        let open = |hook: Arc<dyn ApplyHook>, map: Option<Arc<_>>, fence: Option<Arc<_>>| {
            let listener =
                kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
            let (registry, peers) = (listener.registry(), peers.clone());
            let path = dir.path().to_path_buf();
            async move {
                OpenRaftControlStore::new(
                    1,
                    &peers,
                    Some(&path),
                    &registry,
                    hook,
                    true,
                    None,
                    map,
                    fence,
                )
                .await
            }
        };
        let wait = std::time::Duration::from_secs(10);
        let first = open(Arc::new(NoopApplyHook), None, None).await;
        let first = first.expect("first start");
        let raft = first.raft.clone();
        let (waiting, trigger) = (raft.wait(Some(wait)), raft.trigger());
        let elected = waiting.current_leader(1, "elected");
        elected.await.expect("elected");
        let tenant = OrgId(Uuid::from_u128(7));
        let create = two_shard_create("ns-purged", tenant);
        first.submit(create).await.expect("create");
        // One split is recorded, and the other only prepared (I-L17).
        let split = |source: [u8; 32], end, from, new| {
            let mid = kiseki_log::auto_split::compute_midpoint(&source, &end);
            super::super::splits::PreparedSplit {
                number: 0,
                namespace_id: "ns-purged".into(),
                source: ShardId(Uuid::from_u128(from)),
                new: ShardId(Uuid::from_u128(new)),
                midpoint: mid.expect("divisible"),
                leader: NodeId(1),
                members: vec![NodeId(1)],
            }
        };
        let made = split([0; 32], [0x7f; 32], 0x10, 0x12);
        let prepared = split([0x80; 32], [0xff; 32], 0x11, 0x13);
        for cmd in [made.prepare(), made.record(), prepared.prepare()] {
            let answer = first.submit(cmd).await.expect("split");
            let refused = matches!(answer, ControlResponse::SplitRejected { .. });
            assert!(!refused, "{answer:?}");
        }
        let hold = ControlCommand::SetRetentionHold {
            hold_id: "h1".to_owned(),
            record: super::super::commands::RetentionHoldRecord {
                scope: super::super::commands::RetentionHoldScope::Org(tenant),
                at_ms: 7,
                ttl_seconds: 0,
                reason: "litigation".to_owned(),
            },
        };
        first.submit(hold).await.expect("hold");
        let devices = ControlCommand::UpsertNodeInventory {
            node_id: NodeId(1),
            inventory: super::super::state_machine::tests::inventory(1, 1500, 8000),
        };
        first.submit(devices).await.expect("devices");
        trigger.snapshot().await.expect("snapshot");
        let built = waiting.metrics(|m| m.snapshot == m.last_applied, "built");
        let last = built.await.expect("built").snapshot.expect("its id");
        trigger.purge_log(last.index()).await.expect("purge");
        let purged = waiting.purged(Some(last), "purged");
        purged.await.expect("purged");
        // One more command, which only the log has.
        let drain = ControlCommand::SetNodeDraining {
            node_id: NodeId(2),
            draining: true,
        };
        first.submit(drain).await.expect("drain");
        let before = first.state().snapshot().await;
        raft.shutdown().await.expect("shutdown");
        drop((first, waiting, raft));

        // As a restarted server has it: its bootstrap shard, nothing else.
        let shards = Arc::new(kiseki_log::RaftShardStore::new(1, peers.clone(), None));
        let bootstrap = super::super::state_machine::BOOTSTRAP_SHARD;
        let (config, own) = (
            kiseki_log::ShardConfig::default(),
            OrgId(Uuid::from_u128(1)),
        );
        shards.create_shard(bootstrap, own, NodeId(1), config, None);
        let hook = Arc::new(ShardStoreApplyHook::new(Arc::clone(&shards), 1));
        let map = Arc::new(kiseki_control::shard_topology::NamespaceShardMapStore::new());
        let fence = Arc::new(kiseki_chunk::ReclaimFence::new());
        // The first store may still be releasing its files.
        let deadline = tokio::time::Instant::now() + wait;
        let second = loop {
            let (map, fence) = (Arc::clone(&map), Arc::clone(&fence));
            match open(hook.clone(), Some(map), Some(fence)).await {
                Ok(store) => break store,
                Err(e) => assert!(tokio::time::Instant::now() < deadline, "no start: {e}"),
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        };
        let applied = second.raft.wait(Some(wait));
        let applied = applied.metrics(|m| m.last_applied > Some(last), "the log after it");
        applied.await.expect("the drain is applied again");
        assert_eq!(second.state().snapshot().await, before);
        assert_eq!(map.shard_count("ns-purged"), Some(3));
        assert_eq!(fence.held(), 1);
        let recorder = RecordingRegistrar::default();
        let mut known = Vec::new();
        let namespaces = second.rehydrate_gateway_namespaces(&recorder, |id| known.push(id));
        assert_eq!(namespaces.await, 1);
        for id in 0x10..=0x13 {
            let id = ShardId(Uuid::from_u128(id));
            // A split's shard is opened beside the log, so perhaps after it.
            let deadline = tokio::time::Instant::now() + wait;
            while shards.shard_tenant(id) != Some(tenant) {
                let late = tokio::time::Instant::now() > deadline;
                assert!(!late, "the group of {id:?} is not open");
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            assert!(known.contains(&id), "{id:?} gets no hydrator");
        }
        second.raft.shutdown().await.expect("shutdown");
        drop(second);
        // The shard store owns a runtime, which must not end in async code.
        let ended = tokio::task::spawn_blocking(move || drop((hook, shards)));
        ended.await.expect("the shard store ended");
    }

    /// Re-review of the I-C2b fix (M1): losing leadership mid-wait is an
    /// error, never a match.
    #[test]
    fn a_wait_that_loses_leadership_fails() {
        assert_eq!(
            voters_wait_step(false, None, 5),
            VotersWaitStep::LostLeadership
        );
        assert_eq!(
            voters_wait_step(false, Some(&[9, 9]), 5),
            VotersWaitStep::LostLeadership
        );
        assert_eq!(
            voters_wait_step(true, Some(&[5, 4]), 5),
            VotersWaitStep::Wait
        );
        assert_eq!(
            voters_wait_step(true, Some(&[5, 6]), 5),
            VotersWaitStep::Matched
        );
        assert_eq!(voters_wait_step(true, None, 5), VotersWaitStep::Matched);
    }
}
