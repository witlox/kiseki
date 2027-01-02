//! State machine for the control-plane Raft group (ADR-033 §4).
//!
//! Holds `HashMap<namespace_id, NamespaceShardMapSnapshot>` — a
//! deterministic projection of the namespace topology that every
//! replica converges on. The snapshot type intentionally lives next
//! to the state machine (not in `kiseki-control`) because the apply
//! hook serializes it onto the Raft log; reusing
//! `kiseki_control::shard_topology::NamespaceShardMap` would couple
//! the dependency-firewalled control crate to openraft (which it
//! must not depend on per the ADV-3 firewall comment in
//! `kiseki-control/Cargo.toml`).
//!
//! `NamespaceShardMapSnapshot` is a one-to-one reflection of the
//! production shape — gateway routing code can convert a snapshot
//! back into `NamespaceShardMap` via `to_topology()` without
//! semantic loss.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::io::Cursor;
use std::sync::Arc;

use arc_swap::ArcSwap;
use futures::TryStreamExt;
use kiseki_common::ids::{NamespaceId, NodeId, OrgId, ShardId};
use kiseki_common::ClusterDeviceCatalog;
use kiseki_composition::rights::SealedRecord;
use kiseki_control::advisory_policy::Policies;
use kiseki_control::cache_policy::Policies as CachePolicies;
use kiseki_control::crypto_boundary::{Against, Boundary, Shown};
use kiseki_control::first_shards::Bounds;
use kiseki_control::node_lifecycle::NodeState;
use kiseki_control::operation_records::{RecordsChange, RecordsSettings};
use kiseki_control::quotas::{Limits, Whose};
use kiseki_control::shard_topology::{
    NamespaceCreationState, NamespaceShardMap, NamespaceShardMapStore, ShardRange,
};
use kiseki_control::tenant_policy_kernel::compression_allowed;
use kiseki_gateway::mem_gateway::{CapacityTerms, NamespaceCapacity};
use kiseki_gateway::rates::Ops;
use openraft::alias::{LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf};
use openraft::storage::{EntryResponder, RaftStateMachine};
use openraft::{EntryPayload, OptionalSend, RaftSnapshotBuilder};
use serde::{Deserialize, Serialize};

use super::by_itself::{ByItself, Merging};
use super::closed::ClosedMerge;
use super::commands::{ControlCommand, NamespaceFidelity, ShardRecord};
use super::forced::{ForcedRemoval, ForcedRemovals};
use super::key_counts::KeyCounts;
use super::merges::{MergedShard, PreparedMerge};
use super::operation_records::Switches;
use super::organizations::OrganizationRecord;
use super::quotas::QuotaRecords;
use super::splits::PreparedSplit;
use super::store::ApplyHook;
use super::types::{ControlResponse, ControlTypeConfig};
use kiseki_log::maintenance::InMaintenance;

type C = ControlTypeConfig;

/// One namespace's shard map as carried in the control-plane Raft
/// state machine. Mirrors `kiseki_control::NamespaceShardMap` but
/// owns its own serde derives so it can ride the Raft log + snapshot
/// stream without imposing those on the dependency-firewalled
/// `kiseki-control` crate.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NamespaceShardMapSnapshot {
    /// Stable namespace identifier.
    pub namespace_id: String,
    /// Owning tenant.
    pub tenant_id: OrgId,
    /// Monotonically increasing version on every successful apply.
    /// Useful for cache-invalidation: a routing-cache entry whose
    /// observed version is less than the state machine's is stale.
    pub version: u64,
    /// One per shard. Sorted by `range_start`. A shard that was merged into
    /// another one is not here but in `merged_shards`.
    pub shards: Vec<ShardSnapshot>,
    /// Full gateway-side namespace fidelity captured at creation
    /// (PR #232). Persisted in the state machine so snapshot install
    /// and the boot drain pass (`rehydrate_gateway_namespaces`)
    /// restore the creator's tier policy / size-band pools / flags —
    /// not defaults.
    pub fidelity: NamespaceFidelity,
}

/// All that says which shards there are.
#[derive(Debug, Default)]
pub(crate) struct Topology {
    /// Each with its tenant and its map.
    pub(crate) namespaces: Vec<(String, OrgId, Vec<ShardSnapshot>)>,
    pub(crate) splits: Vec<PreparedSplit>,
    pub(crate) merges: Vec<PreparedMerge>,
    /// In whose maps the shards were that a merge has left open.
    pub(crate) merged_in: Vec<String>,
    pub(crate) draining: HashSet<NodeId>,
    pub(crate) evicted: HashSet<NodeId>,
    pub(crate) by_itself: ByItself,
    pub(crate) merging: Merging,
    /// How many members of the control plane are not evicted.
    pub(crate) nodes: u32,
}

/// One shard's record.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShardSnapshot {
    /// Stable shard id.
    pub shard_id: ShardId,
    /// Inclusive lower bound of the 256-bit key range.
    pub range_start: [u8; 32],
    /// Exclusive upper bound of the 256-bit key range.
    pub range_end: [u8; 32],
    /// Best-effort leader placement.
    pub leader_node: NodeId,
    /// The shard's Raft voters (D28g). Empty means every node.
    #[serde(default)]
    pub members: Vec<NodeId>,
    /// The shard whose split made this one (I-L17). A node opens such a shard
    /// as one that takes nothing before its birth.
    #[serde(default)]
    pub split_from: Option<ShardId>,
}

impl ShardSnapshot {
    /// Where a split cuts this shard. `None`: it cannot be divided.
    pub(crate) fn midpoint(&self) -> Option<[u8; 32]> {
        kiseki_log::auto_split::compute_midpoint(&self.range_start, &self.range_end)
    }
}

impl NamespaceShardMapSnapshot {
    /// Convert this snapshot to the production
    /// `kiseki_control::NamespaceShardMap`.
    #[must_use]
    pub fn to_topology(&self) -> NamespaceShardMap {
        NamespaceShardMap {
            namespace_id: self.namespace_id.clone(),
            tenant_id: self.tenant_id,
            version: self.version,
            shards: self
                .shards
                .iter()
                .map(|s| ShardRange {
                    shard_id: s.shard_id,
                    range_start: s.range_start,
                    range_end: s.range_end,
                    leader_node: s.leader_node,
                    members: s.members.clone(),
                })
                .collect(),
            // Once the namespace exists in the control-plane Raft
            // state machine it is by definition Active — partial
            // creates are rolled back by the leader before the
            // CreateNamespace command commits (ADV-033-1).
            state: NamespaceCreationState::Active,
        }
    }
}

/// What tells a share, and when it was recorded, ms since the epoch.
type KeyShare = ([u8; 32], u64);

/// By tenant.
type KeyShares = std::collections::BTreeMap<uuid::Uuid, Vec<KeyShare>>;

/// Each was drawn by a node for a configuration that the tenant's admin named, and a tenant that
/// has keys gets no new one.
const SHARES_KNOWN: usize = 64;

/// One snapshot of the entire control-plane state — used both for
/// openraft's snapshot install/build path and for unit tests that
/// want to deterministically inspect the post-apply state.
///
/// ADR-049 phase 1 added `catalog` with `#[serde(default)]` so a
/// pre-upgrade snapshot (no `catalog` field) decodes cleanly into
/// `ClusterDeviceCatalog::default()`. Subsequent
/// `UpsertNodeInventory` / `SetPlacementPolicy` /
/// `SetWorkloadParams` applies then populate it. Q36 acceptance.
///
/// A field that this version does not know is an error. A node that passed it
/// over would lose what a later version keeps in it, go on as if nobody had said
/// it, and give its own snapshot without it to others. So a node that is behind
/// takes no snapshot of a later version until it is upgraded too.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlSnapshot {
    /// All namespaces known to the control plane.
    pub namespaces: HashMap<String, NamespaceShardMapSnapshot>,
    /// ADR-049 cluster device catalog. `#[serde(default)]` keeps
    /// pre-upgrade snapshots decodable.
    #[serde(default)]
    pub catalog: ClusterDeviceCatalog,
    /// ADR-035 §2 / #342: nodes being drained.
    #[serde(default)]
    pub draining_nodes: std::collections::BTreeSet<NodeId>,
    /// ADR-035 phase 3: drained nodes now holding no slot. Terminal
    /// (I-N1). Each is also in `draining_nodes`, so every exclusion that
    /// set drives keeps applying.
    #[serde(default)]
    pub evicted_nodes: std::collections::BTreeSet<NodeId>,
    /// ADR-051 rev 2 / D28e: active retention holds by id.
    #[serde(default)]
    pub retention_holds: std::collections::BTreeMap<String, super::commands::RetentionHoldRecord>,
    /// I-T4: cluster admins' access requests and the tenants' answers.
    #[serde(default)]
    pub access_requests: kiseki_control::iam::AccessRequests,
    /// The cluster's deployment profile, once recorded (per cluster,
    /// owner decision 2026-12-19). `None` in snapshots from before it.
    #[serde(default)]
    pub cluster_profile: Option<String>,
    /// I-K9, I-CS2: what bounds the age of a read.
    #[serde(default)]
    pub staleness: StalenessRules,
    /// I-L17: the splits in progress, by the shard that is split.
    #[serde(default)]
    pub prepared_splits: std::collections::BTreeMap<uuid::Uuid, PreparedSplit>,
    /// I-L17: the shards that a split was to make and did not. No id is used
    /// again.
    #[serde(default)]
    pub given_up_shards: std::collections::BTreeSet<uuid::Uuid>,
    /// I-L14: the merges in progress, by the lower shard.
    #[serde(default)]
    pub prepared_merges: std::collections::BTreeMap<uuid::Uuid, PreparedMerge>,
    /// I-L14: the shards that were merged into another one.
    #[serde(default)]
    pub merged_shards: std::collections::BTreeMap<uuid::Uuid, MergedShard>,
    /// I-L2: the disks that this group's members had when a shard was made. A
    /// node with another one has lost what it had of the shard.
    #[serde(default)]
    pub shard_disks: std::collections::BTreeMap<uuid::Uuid, BTreeMap<u64, kiseki_raft::DiskId>>,
    /// ADR-058: the S3 access keys that are valid, by id.
    #[serde(default)]
    pub access_keys: std::collections::BTreeMap<String, AccessKeyRecord>,
    /// ADR-059 D8: the rights that tenants' admins set.
    #[serde(default)]
    pub rights: RightsRecords,
    /// ADR-047 R3-13: the requests to force out a dead node.
    #[serde(default)]
    pub forced_removals: ForcedRemovals,
    /// `I-NG7`: which records tenants want.
    #[serde(default)]
    pub operation_records: Switches,
    /// `I-WA12`: whether the advisory service is on, and for how much.
    #[serde(default)]
    pub advisory: Policies,
    /// ADR-003 Rev 3: what each node said last that it has under retiring system keys.
    #[serde(default)]
    pub key_counts: KeyCounts,
    /// `I-K14`: the tenants whose admin has turned compression on.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub compressing: std::collections::BTreeSet<uuid::Uuid>,
    /// `I-T2`: how much each tenant may take.
    #[serde(default, skip_serializing_if = "QuotaRecords::is_empty")]
    pub quotas: QuotaRecords,
    /// `I-L6`: what is set about splits that begin by themselves.
    #[serde(default, skip_serializing_if = "ByItself::is_default")]
    pub by_itself: ByItself,
    /// ADR-034 §2b: the merged shards whose logs are gone. They are not in `merged_shards`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub closed_shards: std::collections::BTreeMap<uuid::Uuid, ClosedMerge>,
    /// `I-O6`: what is in maintenance.
    #[serde(default, skip_serializing_if = "InMaintenance::is_empty")]
    pub maintenance: InMaintenance,
    /// `I-L13`: what is set about merges that begin by themselves.
    #[serde(default, skip_serializing_if = "Merging::is_default")]
    pub merging: Merging,
    /// `I-L10`: with how many shards the buckets begin that a tenant's admin makes, by tenant.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub shard_bounds: std::collections::BTreeMap<uuid::Uuid, Bounds>,
    /// `I-CC9`: what clients may keep on their disks.
    #[serde(default, skip_serializing_if = "CachePolicies::is_unset")]
    pub cache: CachePolicies,
    /// What tells the shares that the nodes take a tenant's keys with (ADR-028, P3). A tenant that
    /// has any does not get Internal keys.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub key_shares: KeyShares,
    /// `I-NG6c`: in which buckets clients may get keys.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub crypto_boundaries: std::collections::BTreeMap<uuid::Uuid, Boundary>,
    /// ADR-025: what a cluster admin calls the tenants, by their id. Until the first is made a node
    /// of the version before can read the snapshots.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub organizations: std::collections::BTreeMap<uuid::Uuid, OrganizationRecord>,
}

/// The rights that tenants' admins set. All of it is sealed, each record under its
/// tenant's key.
type Services = std::collections::BTreeMap<uuid::Uuid, SealedRecord>;

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RightsRecords {
    /// Of namespaces, by id.
    pub namespaces: std::collections::BTreeMap<uuid::Uuid, SealedRecord>,
    /// Of tenants, by id.
    pub tenants: std::collections::BTreeMap<uuid::Uuid, SealedRecord>,
    /// Not rights: what the namespaces that a requester made are called, by id.
    #[serde(default)]
    pub names: std::collections::BTreeMap<uuid::Uuid, SealedRecord>,
    /// Not rights either: who says who somebody of a tenant is, by the tenant's id. One
    /// that has none any more is here all the same: a removed key does not count again.
    #[serde(default)]
    pub providers: std::collections::BTreeMap<uuid::Uuid, SealedRecord>,
    /// What people of a tenant get Kerberos tickets for: by the tenant's id, then its own.
    #[serde(default)]
    pub services: std::collections::BTreeMap<uuid::Uuid, Services>,
}

/// An S3 access key. Its secret is derived from the tenant's root and is in no
/// state (ADR-058 D1).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AccessKeyRecord {
    /// The tenant that whoever signs with the key is.
    pub tenant: OrgId,
    /// When it was recorded, in milliseconds since 1970.
    pub issued_ms: u64,
}

/// What bounds the age of a read beside a namespace's own tags, which are in
/// its [`NamespaceFidelity`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct StalenessRules {
    /// The compliance tags of organisations, by id (I-K9).
    pub tenant_tags: std::collections::BTreeMap<
        uuid::Uuid,
        std::collections::BTreeSet<kiseki_composition::namespace::ComplianceTag>,
    >,
    /// The preferences of namespaces, by id, in milliseconds (I-CS2). A map
    /// of its own, because the bootstrap namespace has no shard map.
    pub preferences_ms: std::collections::BTreeMap<uuid::Uuid, u64>,
    /// How long a read pin of a namespace may last, by id, in milliseconds (`I-V4`).
    #[serde(default)]
    pub longest_pins_ms: std::collections::BTreeMap<uuid::Uuid, u64>,
}

/// The bootstrap shard. It is in no namespace's map, and it is not split:
/// nothing would route to the upper half.
pub const BOOTSTRAP_SHARD: ShardId = ShardId(uuid::Uuid::from_u128(1));

/// The namespace every cluster starts with, and its tenant. What is stored in
/// it lies in [`BOOTSTRAP_SHARD`]. It has no shard map and none can be created
/// for it: what was stored before would be in no shard of that map (I-V2).
pub(super) const BOOTSTRAP_NAMESPACE: (&str, OrgId) = ("default", OrgId(uuid::Uuid::from_u128(1)));

/// The id of [`BOOTSTRAP_NAMESPACE`].
#[must_use]
pub fn bootstrap_namespace() -> NamespaceId {
    NamespaceId(namespace_uuid(BOOTSTRAP_NAMESPACE.0))
}

/// The id that `named` is, or that S3 derives from it as a bucket's name.
#[must_use]
pub fn namespace_uuid(named: &str) -> uuid::Uuid {
    NamespaceId::named(named).0
}

/// Where a split's source shard lives (D41 architect verdict). Counted
/// across every map, so `HashMap` iteration order cannot change it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ShardOwner {
    /// In exactly one namespace's map.
    Mapped(String),
    /// In no map any more: it was merged into this shard.
    Merged(ShardId),
    /// The bootstrap shard.
    Bootstrap,
    /// Nowhere.
    Unknown,
    /// In more than one place.
    Ambiguous,
}

/// Inner state shared between the `RaftStateMachine` impl and
/// outside readers (e.g. routing).
///
/// **`tokio::sync::RwLock` because it is FIFO-fair and lets readers in side by
/// side.** Every read of an object asks for its namespace's bounds and rights
/// here, several times; behind a mutex they queue for each other. This was a
/// `tokio::sync::Mutex` until 2026-12-27, and
/// `futures::lock::Mutex` until 2026-12-13, justified here as being "for
/// compatibility with the openraft `apply` future" — which was never the
/// real constraint; a tokio guard is equally usable in an async trait
/// method. `futures::lock::Mutex::lock()` takes an uncontended mutex
/// without queueing, so a reader looping on it barges ahead of a queued
/// writer indefinitely. Measured in the sibling shard SM
/// (`kiseki-log`, `measure_sm_mutex_contention`): write apply went from
/// **zero completions in 20 s** to 564 us purely by changing the lock.
/// This SM holds the namespace shard map that every node's resolver reads
/// at boot, so the same exposure applied here.
pub(crate) struct StateMachineInner {
    pub(crate) namespaces: HashMap<String, NamespaceShardMapSnapshot>,
    /// ADR-049 cluster device catalog. Mutated by
    /// `UpsertNodeInventory` / `SetPlacementPolicy` /
    /// `SetWorkloadParams` applies. Read by every node's
    /// `await_catalog_ready` + resolver at boot.
    pub(crate) catalog: ClusterDeviceCatalog,
    /// ADR-035 §2 / #342: nodes being drained.
    pub(crate) draining_nodes: std::collections::BTreeSet<NodeId>,
    pub(crate) evicted_nodes: std::collections::BTreeSet<NodeId>,
    pub(crate) retention_holds:
        std::collections::BTreeMap<String, super::commands::RetentionHoldRecord>,
    pub(crate) access_requests: kiseki_control::iam::AccessRequests,
    pub(crate) cluster_profile: Option<String>,
    pub(crate) staleness: StalenessRules,
    pub(crate) prepared_splits: std::collections::BTreeMap<uuid::Uuid, PreparedSplit>,
    pub(crate) given_up_shards: std::collections::BTreeSet<uuid::Uuid>,
    pub(crate) prepared_merges: std::collections::BTreeMap<uuid::Uuid, PreparedMerge>,
    pub(crate) merged_shards: std::collections::BTreeMap<uuid::Uuid, MergedShard>,
    pub(crate) shard_disks:
        std::collections::BTreeMap<uuid::Uuid, BTreeMap<u64, kiseki_raft::DiskId>>,
    pub(crate) access_keys: std::collections::BTreeMap<String, AccessKeyRecord>,
    /// See [`ControlSnapshot::rights`].
    pub(crate) rights: RightsRecords,
    pub(crate) forced_removals: ForcedRemovals,
    pub(crate) operation_records: Switches,
    /// See [`ControlSnapshot::advisory`]. Replaced as a whole, and read without the lock around all
    /// of this: the data path asks at each request that names a workflow.
    pub(crate) advisory: Arc<ArcSwap<Policies>>,
    /// See [`ControlSnapshot::key_counts`].
    pub(crate) key_counts: KeyCounts,
    /// See [`ControlSnapshot::compressing`].
    pub(crate) compressing: std::collections::BTreeSet<uuid::Uuid>,
    /// See [`ControlSnapshot::quotas`].
    pub(crate) quotas: QuotaRecords,
    /// See [`ControlSnapshot::by_itself`].
    pub(crate) by_itself: ByItself,
    /// See [`ControlSnapshot::closed_shards`].
    pub(crate) closed_shards: std::collections::BTreeMap<uuid::Uuid, ClosedMerge>,
    /// See [`ControlSnapshot::maintenance`].
    pub(crate) maintenance: InMaintenance,
    /// See [`ControlSnapshot::merging`].
    pub(crate) merging: Merging,
    /// See [`ControlSnapshot::shard_bounds`].
    shard_bounds: std::collections::BTreeMap<uuid::Uuid, Bounds>,
    /// See [`ControlSnapshot::cache`].
    cache: CachePolicies,
    /// See [`ControlSnapshot::key_shares`].
    key_shares: KeyShares,
    /// See [`ControlSnapshot::crypto_boundaries`].
    crypto_boundaries: std::collections::BTreeMap<uuid::Uuid, Boundary>,
    /// See [`ControlSnapshot::organizations`].
    pub(super) organizations: std::collections::BTreeMap<uuid::Uuid, OrganizationRecord>,
    /// [`ControlStateMachine::capacity_of`] as it was worked out last, by tenant.
    pub(crate) capacity_kept: parking_lot::Mutex<HashMap<uuid::Uuid, Arc<CapacityTerms>>>,
    pub(crate) last_applied_log: Option<LogIdOf<C>>,
    pub(crate) last_membership: StoredMembershipOf<C>,
}

impl StateMachineInner {
    /// Nothing records that a node is `Degraded` or `Failed`.
    fn node_state(&self, node: NodeId) -> NodeState {
        if self.evicted_nodes.contains(&node) {
            NodeState::Evicted
        } else if self.draining_nodes.contains(&node) {
            NodeState::Draining
        } else {
            NodeState::Active
        }
    }

    pub(crate) fn new() -> Self {
        Self {
            namespaces: HashMap::new(),
            catalog: ClusterDeviceCatalog::default(),
            draining_nodes: std::collections::BTreeSet::new(),
            evicted_nodes: std::collections::BTreeSet::new(),
            retention_holds: std::collections::BTreeMap::new(),
            access_requests: kiseki_control::iam::AccessRequests::default(),
            cluster_profile: None,
            staleness: StalenessRules::default(),
            prepared_splits: std::collections::BTreeMap::new(),
            given_up_shards: std::collections::BTreeSet::new(),
            prepared_merges: std::collections::BTreeMap::new(),
            merged_shards: std::collections::BTreeMap::new(),
            shard_disks: std::collections::BTreeMap::new(),
            access_keys: std::collections::BTreeMap::new(),
            rights: RightsRecords::default(),
            forced_removals: ForcedRemovals::default(),
            operation_records: Switches::default(),
            advisory: Arc::default(),
            key_counts: KeyCounts::default(),
            compressing: std::collections::BTreeSet::new(),
            quotas: QuotaRecords::default(),
            by_itself: ByItself::default(),
            closed_shards: std::collections::BTreeMap::new(),
            maintenance: InMaintenance::default(),
            merging: Merging::default(),
            shard_bounds: std::collections::BTreeMap::new(),
            cache: CachePolicies::default(),
            key_shares: KeyShares::new(),
            crypto_boundaries: std::collections::BTreeMap::new(),
            organizations: std::collections::BTreeMap::new(),
            capacity_kept: parking_lot::Mutex::default(),
            last_applied_log: None,
            last_membership: StoredMembershipOf::<C>::default(),
        }
    }

    /// The state as a snapshot holds it.
    fn image(&self) -> ControlSnapshot {
        ControlSnapshot {
            namespaces: self.namespaces.clone(),
            catalog: self.catalog.clone(),
            draining_nodes: self.draining_nodes.clone(),
            evicted_nodes: self.evicted_nodes.clone(),
            retention_holds: self.retention_holds.clone(),
            access_requests: self.access_requests.clone(),
            cluster_profile: self.cluster_profile.clone(),
            staleness: self.staleness.clone(),
            prepared_splits: self.prepared_splits.clone(),
            given_up_shards: self.given_up_shards.clone(),
            prepared_merges: self.prepared_merges.clone(),
            merged_shards: self.merged_shards.clone(),
            shard_disks: self.shard_disks.clone(),
            access_keys: self.access_keys.clone(),
            rights: self.rights.clone(),
            forced_removals: self.forced_removals.clone(),
            operation_records: self.operation_records.clone(),
            advisory: Policies::clone(&self.advisory.load()),
            key_counts: self.key_counts.clone(),
            compressing: self.compressing.clone(),
            quotas: self.quotas.clone(),
            by_itself: self.by_itself,
            closed_shards: self.closed_shards.clone(),
            maintenance: self.maintenance.clone(),
            merging: self.merging.clone(),
            shard_bounds: self.shard_bounds.clone(),
            cache: self.cache.clone(),
            key_shares: self.key_shares.clone(),
            crypto_boundaries: self.crypto_boundaries.clone(),
            organizations: self.organizations.clone(),
        }
    }

    /// The response to `cmd`, and whether its apply hook (and gateway
    /// hydration) may fire. A rejected or duplicate command fires nothing
    /// (D41 architect verdict: the hook used to run for every command,
    /// whatever apply decided).
    pub(super) fn apply_outcome(&mut self, cmd: &ControlCommand) -> (ControlResponse, bool) {
        match cmd {
            ControlCommand::PrepareSplit { .. } => return self.prepare_split(cmd),
            ControlCommand::RecordSplit { .. } => return self.apply_split(cmd),
            ControlCommand::AbandonSplit {
                source_shard_id,
                new_shard_id,
            } => {
                let ended = self.abandon_split(*source_shard_id, *new_shard_id);
                return (ControlResponse::Applied, ended);
            }
            ControlCommand::PrepareMerge {
                lower_shard_id,
                upper_shard_id,
            } => return self.prepare_merge(*lower_shard_id, *upper_shard_id),
            ControlCommand::RecordMerge {
                number,
                lower_shard_id,
                upper_shard_id,
            } => return self.record_merge(*number, *lower_shard_id, *upper_shard_id),
            ControlCommand::AbandonMerge {
                number,
                lower_shard_id,
                ..
            } => {
                let ended = self.abandon_merge(*number, *lower_shard_id);
                return (ControlResponse::Applied, ended);
            }
            ControlCommand::CloseMerged { shard_id, left } => {
                return self.close_merged(*shard_id, left);
            }
            _ => {}
        }
        let r = self.apply_command(cmd);
        let dispatch = !matches!(
            r,
            ControlResponse::PolicyRejected { .. }
                | ControlResponse::SplitRejected { .. }
                // Its shards are not in the map; they get no Raft group.
                | ControlResponse::NamespaceExists { .. }
        );
        (r, dispatch)
    }

    /// ADR-058 D2: counted here, where every replica counts alike.
    fn record_access_key(&mut self, tenant: OrgId, id: &str, issued_ms: u64) -> ControlResponse {
        let max = kiseki_control::access_keys::MAX_ACCESS_KEYS;
        let refused = |reason| ControlResponse::AccessRejected { reason };
        if self.access_keys.contains_key(id) {
            return refused("the id is in use".to_owned());
        }
        let own = self.access_keys.values().filter(|key| key.tenant == tenant);
        if own.count() >= max {
            return refused(format!("the tenant has {max} access keys; revoke one"));
        }
        let key = AccessKeyRecord { tenant, issued_ms };
        self.access_keys.insert(id.to_owned(), key);
        ControlResponse::Applied
    }

    /// Whose namespace this is, if there is one.
    fn namespace_tenant(&self, namespace: NamespaceId) -> Option<OrgId> {
        if namespace == bootstrap_namespace() {
            return Some(BOOTSTRAP_NAMESPACE.1);
        }
        let known = self.namespaces.get(&namespace.0.to_string());
        known.map(|namespace| namespace.tenant_id)
    }

    /// The namespaces of `tenant`, with the limit of each and whether a retention hold keeps what
    /// is replaced in it.
    fn capacity_terms(&self, tenant: OrgId) -> Vec<NamespaceCapacity> {
        use super::commands::RetentionHoldScope as Scope;
        use kiseki_composition::namespace::ComplianceTag::Hipaa;
        let holds = || self.retention_holds.values().map(|hold| &hold.scope);
        let all_held = holds().any(|on| matches!(on, Scope::Org(of) if *of == tenant));
        let held: std::collections::BTreeSet<_> = holds()
            .filter_map(|on| match on {
                Scope::Namespace(named) => Some(namespace_uuid(named)),
                Scope::Org(_) => None,
            })
            .collect();
        // ADR-010 T6: where HIPAA applies, what is replaced stays for six years.
        let all_held = all_held || self.has_hipaa(tenant);
        let made = self.namespaces.iter();
        let made = made.filter(|(_, n)| n.tenant_id == tenant);
        let tagged = |n: &NamespaceShardMapSnapshot| n.fidelity.compliance_tags.contains(&Hipaa);
        let made = made.map(|(name, n)| (namespace_uuid(name), tagged(n)));
        let first = (BOOTSTRAP_NAMESPACE.1 == tenant).then(|| (bootstrap_namespace().0, false));
        // One that is there twice counts by what was made.
        let all: std::collections::BTreeMap<_, _> = first.into_iter().chain(made).collect();
        let all = all.into_iter().map(|(id, tagged)| {
            let namespace = NamespaceId(id);
            NamespaceCapacity {
                namespace,
                limit: self.quotas.of(Whose::Namespace(tenant, namespace)).capacity,
                held: all_held || tagged || held.contains(&id),
            }
        });
        all.collect()
    }

    /// Whether HIPAA applies to all that `tenant` has.
    fn has_hipaa(&self, tenant: OrgId) -> bool {
        use kiseki_composition::namespace::ComplianceTag::Hipaa;
        let tags = self.staleness.tenant_tags.get(&tenant.0);
        tags.is_some_and(|tags| tags.contains(&Hipaa))
    }

    /// ADR-042 §10.1 B2: why no client of `tenant` gets a key, whatever is set. Equal content in
    /// two of its buckets is one chunk with one key, so a tag on one counts for all.
    fn against_keys(&self, tenant: OrgId) -> Option<Against> {
        use kiseki_composition::namespace::ComplianceTag::Hipaa;
        let mut theirs = self.namespaces.values().filter(|n| n.tenant_id == tenant);
        if self.has_hipaa(tenant) || theirs.any(|n| n.fidelity.compliance_tags.contains(&Hipaa)) {
            return Some(Against::Hipaa);
        }
        let has_own = self.key_shares.contains_key(&tenant.0);
        has_own.then_some(Against::OwnKey)
    }

    /// Where `shard` lives, counted across every map so iteration order cannot
    /// change the answer.
    pub(crate) fn owner_of(&self, shard: ShardId) -> ShardOwner {
        let maps = self.namespaces.iter();
        let mut mapped = maps.filter(|(_, m)| m.shards.iter().any(|s| s.shard_id == shard));
        if let Some(into) = self.merged_to(shard) {
            return ShardOwner::Merged(into);
        }
        match (mapped.next(), mapped.next(), shard == BOOTSTRAP_SHARD) {
            (None, _, true) => ShardOwner::Bootstrap,
            (None, _, false) => ShardOwner::Unknown,
            (Some((ns, _)), None, false) => ShardOwner::Mapped(ns.clone()),
            _ => ShardOwner::Ambiguous,
        }
    }

    /// The record of `shard`, in whichever map it is.
    pub(super) fn shard_record(&self, shard: ShardId) -> Option<&ShardSnapshot> {
        let mut shards = self.namespaces.values().flat_map(|m| m.shards.iter());
        shards.find(|s| s.shard_id == shard)
    }

    /// Why `cmd` must not make a namespace, if so (ADR-059 D8).
    fn is_no_new_namespace(
        &self,
        cmd: &ControlCommand,
        namespace: &str,
        tenant: OrgId,
    ) -> Option<&'static str> {
        // Otherwise a tenant could have the place before the cluster needs it.
        let clusters = namespace_uuid(namespace) == NamespaceId::AUDIT_SEGMENTS.0;
        if clusters != (tenant == OrgId::CLUSTER) {
            return Some("the cluster's own tenant has its own namespace, and nobody else has it");
        }
        let list = match cmd {
            // Its list and its name are kept under the id. Under another spelling of it
            // they would take the place of those of a namespace that is there.
            ControlCommand::MakeNamespace { .. }
                if namespace_uuid(namespace).to_string() != namespace =>
            {
                return Some("a new namespace is named by its id, as S3 asks for it");
            }
            ControlCommand::MakeNamespace { rights, .. } => rights.as_ref(),
            _ => None,
        };
        // Whoever asked had seen no settings. Without the list that they give, those whom
        // they let in would find the namespace shut.
        let unlisted = list.is_none() && self.rights.tenants.contains_key(&tenant.0);
        unlisted.then_some("the tenant has settings for new namespaces now; try again")
    }

    #[allow(clippy::too_many_lines)] // 4 idempotent variants — splitting hides the parallel structure
    fn apply_command(&mut self, cmd: &ControlCommand) -> ControlResponse {
        self.capacity_kept.get_mut().clear();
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
                let bootstrap = namespace_uuid(namespace_id) == bootstrap_namespace().0;
                if bootstrap || self.namespaces.contains_key(namespace_id) {
                    // Changes nothing, and says so: the proposer's record
                    // must not claim a creation (I-A7).
                    return ControlResponse::NamespaceExists {
                        namespace_id: namespace_id.clone(),
                    };
                }
                if self.maintenance.all && *tenant_id != OrgId::CLUSTER {
                    let reason = super::maintenance::IN_MAINTENANCE.to_owned();
                    return ControlResponse::SplitRejected { reason };
                }
                if let Some(reason) = self.is_no_new_namespace(cmd, namespace_id, *tenant_id) {
                    let reason = reason.to_owned();
                    return ControlResponse::SplitRejected { reason };
                }
                let taken = |s: ShardId| self.is_of_a_split(s) || self.is_merged(s);
                if let Some(s) = shards.iter().find(|s| taken(s.shard_id)) {
                    let reason = format!("shard {:?} belongs to a split or a merge", s.shard_id.0);
                    return ControlResponse::SplitRejected { reason };
                }
                let mut shards: Vec<ShardSnapshot> =
                    shards.iter().map(shard_record_to_snapshot).collect();
                shards.sort_by_key(|s| s.range_start);
                let count = u32::try_from(shards.len()).unwrap_or(u32::MAX);
                self.namespaces.insert(
                    namespace_id.clone(),
                    NamespaceShardMapSnapshot {
                        namespace_id: namespace_id.clone(),
                        tenant_id: *tenant_id,
                        version: 1,
                        shards,
                        fidelity: fidelity.clone(),
                    },
                );
                if let ControlCommand::MakeNamespace { rights, name, .. } = cmd {
                    let id = namespace_uuid(namespace_id);
                    let list = rights.iter().map(|rights| (id, rights.clone()));
                    self.rights.namespaces.extend(list);
                    let name = name.iter().map(|name| (id, name.clone()));
                    self.rights.names.extend(name);
                }
                ControlResponse::NamespaceCreated { shard_count: count }
            }
            ControlCommand::PrepareSplit { .. }
            | ControlCommand::RecordSplit { .. }
            | ControlCommand::AbandonSplit { .. }
            | ControlCommand::PrepareMerge { .. }
            | ControlCommand::RecordMerge { .. }
            | ControlCommand::AbandonMerge { .. }
            | ControlCommand::CloseMerged { .. } => self.apply_outcome(cmd).0,
            ControlCommand::UpsertNodeInventory { node_id, inventory } => {
                // ADR-049 I-DI6: idempotent on identical inputs. Compare
                // against current state; skip the mutation if unchanged
                // so a re-publish during refresh churn does NOT bump
                // `inventory_change_ms`.
                let changed = self
                    .catalog
                    .inventories
                    .get(node_id)
                    .is_none_or(|cur| cur != inventory);
                if changed {
                    self.catalog.inventories.insert(*node_id, inventory.clone());
                    // `inventory_change_ms` is for D10 observability
                    // only and explicitly NOT the quiescence clock
                    // (rev-4 N-5 fix). `policy_change_ms` stays put.
                    // #373 item 3: the proposer's refresh stamp, never the
                    // apply-time clock, so every replica stores the same
                    // value. Monotone.
                    self.catalog.inventory_change_ms =
                        self.catalog.inventory_change_ms.max(inventory.refreshed_ms);
                }
                ControlResponse::Applied
            }
            ControlCommand::SetPlacementPolicy { policy, at_ms } => {
                // ADR-049 I-DI9 (apply-time gate): re-resolve budgets
                // against current inventories under the new policy;
                // reject the LogCommand at apply if the cluster-
                // aggregate Absolute pre-check trips. Per-node I-DI8
                // checks land alongside the BestEffort `policy_apply_
                // rebudget` event stream in phase 4 admin RPC.
                //
                // Deterministic: every replica's `catalog.inventories`
                // converges via prior `UpsertNodeInventory` applies;
                // every replica's I-DI9 evaluation against that state
                // produces the same decision. Implementer property
                // test: two distinct replicas applying the same
                // ControlCommand from the same prior state MUST
                // agree on accept-or-reject.
                if self.catalog.policy == *policy {
                    ControlResponse::Applied
                } else {
                    let mut probe = self.catalog.clone();
                    probe.policy = policy.clone();
                    match crate::cluster_control::resolver::compute_cluster_budgets(&probe) {
                        Ok(_) => {
                            self.catalog.policy = policy.clone();
                            self.catalog.policy_revision =
                                self.catalog.policy_revision.saturating_add(1);
                            // #373 item 3: the proposer's stamp (monotone).
                            self.catalog.policy_change_ms =
                                self.catalog.policy_change_ms.max(*at_ms);
                            ControlResponse::Applied
                        }
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "ADR-049 I-DI9: SetPlacementPolicy rejected at apply time"
                            );
                            ControlResponse::PolicyRejected {
                                reason: format!("{err}"),
                            }
                        }
                    }
                }
            }
            ControlCommand::SetNodeDraining { node_id, draining } => {
                // I-N1: Evicted is terminal; neither a new drain nor a
                // cancel (I-N7) changes an evicted node.
                let to = if *draining {
                    NodeState::Draining
                } else {
                    NodeState::Active
                };
                let now = self.node_state(*node_id);
                if now == NodeState::Evicted {
                    let reason = format!("node {} is out of the cluster for good", node_id.0);
                    return ControlResponse::AccessRejected { reason };
                }
                if !now.can_transition_to(to) {
                    return ControlResponse::Applied;
                }
                if *draining {
                    self.draining_nodes.insert(*node_id);
                } else {
                    self.draining_nodes.remove(node_id);
                    self.forced_removals.end(*node_id);
                }
                ControlResponse::Applied
            }
            ControlCommand::SetNodeEvicted { node_id } => {
                // ADR-035 phase 3: only a draining node is evicted.
                let now = self.node_state(*node_id);
                if now.can_transition_to(NodeState::Evicted) {
                    self.evicted_nodes.insert(*node_id);
                    self.forced_removals.end(*node_id);
                }
                ControlResponse::Applied
            }
            ControlCommand::ProposeForcedRemoval { request } => {
                let node = &request.node;
                let drains =
                    self.draining_nodes.contains(node) && !self.evicted_nodes.contains(node);
                let index = openraft::log_id::RaftLogId::index;
                let number = self.last_applied_log.as_ref().map_or(0, index);
                match self.forced_removals.propose(number, request, drains) {
                    Ok(()) => ControlResponse::ForcedRemovalProposed { number },
                    Err(reason) => ControlResponse::ForcedRemovalRejected { reason },
                }
            }
            ControlCommand::AnswerForcedRemoval {
                number,
                admin,
                approve,
                at_ms,
            } => {
                let answered = self
                    .forced_removals
                    .answer(*number, admin, *approve, *at_ms);
                match answered {
                    Ok(()) => ControlResponse::Applied,
                    Err(reason) => ControlResponse::ForcedRemovalRejected { reason },
                }
            }
            ControlCommand::SetRetentionHold { hold_id, record } => {
                // The first record stands. The same hold sent again is a
                // retry; another one under its id changes nothing and says so.
                let held = self
                    .retention_holds
                    .entry(hold_id.clone())
                    .or_insert_with(|| record.clone());
                if held.same_hold(record) {
                    ControlResponse::Applied
                } else {
                    ControlResponse::HoldExists {
                        hold_id: hold_id.clone(),
                    }
                }
            }
            ControlCommand::ReleaseRetentionHold { hold_id } => {
                self.retention_holds.remove(hold_id);
                ControlResponse::Applied
            }
            ControlCommand::RecordAccessRequest { request } => {
                match self.access_requests.record(request.clone()) {
                    Ok(()) => ControlResponse::Applied,
                    Err(e) => ControlResponse::AccessRejected {
                        reason: e.to_string(),
                    },
                }
            }
            ControlCommand::AnswerAccessRequest {
                request_id,
                approve,
                at_ms,
            } => match self.access_requests.answer(request_id, *approve, *at_ms) {
                Ok(()) => ControlResponse::Applied,
                Err(e) => ControlResponse::AccessRejected {
                    reason: e.to_string(),
                },
            },
            ControlCommand::SetClusterProfile { profile } => {
                // The first record stands; a later one changes nothing.
                if self.cluster_profile.is_none() {
                    self.cluster_profile = Some(profile.clone());
                }
                ControlResponse::Applied
            }
            ControlCommand::RecordTenantTags { tenant_id, tags } => {
                let kept = self.staleness.tenant_tags.entry(tenant_id.0).or_default();
                kept.extend(tags.iter().cloned());
                ControlResponse::Applied
            }
            ControlCommand::CreateOrganization {
                tenant_id,
                name,
                tags,
            } => self.create_organization(*tenant_id, name, tags),
            ControlCommand::RecordAccessKey {
                tenant_id,
                id,
                issued_ms,
            } => self.record_access_key(*tenant_id, id, *issued_ms),
            ControlCommand::RevokeAccessKey { tenant_id, id } => {
                if self.access_keys.get(id).map(|key| key.tenant) != Some(*tenant_id) {
                    // Whether another tenant has it is not said (I-T1).
                    let reason = "the tenant has no such access key".to_owned();
                    return ControlResponse::AccessRejected { reason };
                }
                self.access_keys.remove(id);
                ControlResponse::Applied
            }
            ControlCommand::SetNamespaceRights {
                tenant_id,
                namespace_id,
                replaces,
                rights,
            } => {
                if self.namespace_tenant(*namespace_id) != Some(*tenant_id) {
                    // Whether another tenant has it is not said (I-T1).
                    let reason = "the tenant has no such namespace".to_owned();
                    return ControlResponse::AccessRejected { reason };
                }
                set_rights(
                    &mut self.rights.namespaces,
                    namespace_id.0,
                    *replaces,
                    rights,
                )
            }
            ControlCommand::SetTenantRights {
                tenant_id,
                replaces,
                rights,
            } => set_rights(&mut self.rights.tenants, tenant_id.0, *replaces, rights),
            ControlCommand::SetTenantProviders {
                tenant_id,
                replaces,
                providers,
            } => {
                let all = &mut self.rights.providers;
                set_rights(all, tenant_id.0, *replaces, providers)
            }
            ControlCommand::SetTenantServices {
                tenant_id,
                replaces,
                providers,
                services,
            } => {
                let all = &mut self.rights.providers;
                let done = set_rights(all, tenant_id.0, *replaces, providers);
                if matches!(done, ControlResponse::Applied) {
                    let of = self.rights.services.entry(tenant_id.0).or_default();
                    for (id, service) in services {
                        match service {
                            Some(service) => of.insert(*id, service.clone()),
                            None => of.remove(id),
                        };
                    }
                }
                done
            }
            ControlCommand::SetOperationRecords { tenant_id, change } => {
                if let RecordsChange::ReadsIn(namespace, _) = change {
                    if self.namespace_tenant(*namespace) != Some(*tenant_id) {
                        // Whether another tenant has it is not said (I-T1).
                        let reason = "the tenant has no such namespace".to_owned();
                        return ControlResponse::AccessRejected { reason };
                    }
                }
                self.operation_records.turn(*tenant_id, *change);
                ControlResponse::Applied
            }
            ControlCommand::SetLongestPin {
                tenant_id,
                namespace,
                longest_ms,
            } => {
                if self.namespace_tenant(*namespace) != Some(*tenant_id) {
                    let reason = super::read_pins::NOT_THERE.to_owned();
                    return ControlResponse::AccessRejected { reason };
                }
                let longest = &mut self.staleness.longest_pins_ms;
                match longest_ms {
                    Some(ms) => longest.insert(namespace.0, *ms),
                    None => longest.remove(&namespace.0),
                };
                ControlResponse::Applied
            }
            ControlCommand::SetAdvisoryPolicy { tenant, change } => {
                let mut all = Policies::clone(&self.advisory.load());
                match all.change(*tenant, change) {
                    Ok(()) => {
                        self.advisory.store(Arc::new(all));
                        ControlResponse::Applied
                    }
                    Err(why) => ControlResponse::AccessRejected {
                        reason: why.to_string(),
                    },
                }
            }
            ControlCommand::RecordKeyShare {
                tenant_id,
                check,
                at_ms,
            } => {
                let known = self.key_shares.entry(tenant_id.0).or_default();
                if !known.iter().any(|(there, _)| there == check) {
                    if known.len() >= SHARES_KNOWN {
                        return ControlResponse::AccessRejected {
                            reason: format!("the tenant has {SHARES_KNOWN} shares already"),
                        };
                    }
                    known.push((*check, *at_ms));
                }
                ControlResponse::Applied
            }
            ControlCommand::SetCryptoBoundary {
                tenant_id,
                namespace,
                change,
            } => {
                let reject = |reason: &str| ControlResponse::AccessRejected {
                    reason: reason.to_owned(),
                };
                if self.namespace_tenant(*namespace) != Some(*tenant_id)
                    || *tenant_id == OrgId::CLUSTER
                {
                    return reject("the tenant has no such namespace");
                }
                if let Some(against) = self.against_keys(*tenant_id).filter(|_| change.is_on()) {
                    return reject(against.why());
                }
                let had = self.crypto_boundaries.get(&namespace.0);
                let Ok(set) = had.copied().unwrap_or_default().after(*change) else {
                    return reject(super::crypto_boundary::POLICY_REQUIRED);
                };
                if set == Boundary::default() {
                    self.crypto_boundaries.remove(&namespace.0);
                } else {
                    self.crypto_boundaries.insert(namespace.0, set);
                }
                ControlResponse::Applied
            }
            ControlCommand::SetCachePolicy { tenant, change } => {
                match self.cache.change(*tenant, change) {
                    Ok(()) => ControlResponse::Applied,
                    Err(why) => ControlResponse::AccessRejected {
                        reason: why.to_string(),
                    },
                }
            }
            ControlCommand::RecordKeyCount {
                node,
                counted,
                at_ms,
            } => match self.key_counts.record(*node, *counted, *at_ms) {
                Ok(()) => ControlResponse::Applied,
                Err(reason) => ControlResponse::AccessRejected { reason },
            },
            ControlCommand::SetQuota { whose, change } => {
                if let Whose::Namespace(tenant, namespace) = whose {
                    if self.namespace_tenant(*namespace) != Some(*tenant) {
                        let reason = super::read_pins::NOT_THERE.to_owned();
                        return ControlResponse::AccessRejected { reason };
                    }
                }
                match self.quotas.set(*whose, *change) {
                    Ok(()) => ControlResponse::Applied,
                    Err(reason) => ControlResponse::AccessRejected { reason },
                }
            }
            ControlCommand::SetSplitsByItself { change } => match self.by_itself.set(*change) {
                Ok(()) => ControlResponse::Applied,
                Err(reason) => ControlResponse::AccessRejected { reason },
            },
            ControlCommand::SetMaintenance { shard_id, on } => self.set_maintenance(*shard_id, *on),
            ControlCommand::SetMergesByItself {
                below_pct,
                after_hours,
            } => match self.merging.set(*below_pct, *after_hours) {
                Ok(()) => ControlResponse::Applied,
                Err(reason) => ControlResponse::AccessRejected { reason },
            },
            ControlCommand::KeepShards {
                tenant_id,
                namespace,
                below_pct,
            } => {
                if self.namespace_tenant(*namespace) != Some(*tenant_id) {
                    let reason = super::read_pins::NOT_THERE.to_owned();
                    return ControlResponse::AccessRejected { reason };
                }
                self.merging.keep(*namespace, *below_pct);
                ControlResponse::Applied
            }
            ControlCommand::SetShardBounds { tenant_id, bounds } => {
                if bounds.is_some_and(|bounds| !bounds.are_valid()) {
                    let reason = "no such bounds can hold".to_owned();
                    return ControlResponse::AccessRejected { reason };
                }
                match bounds {
                    Some(bounds) => self.shard_bounds.insert(tenant_id.0, *bounds),
                    None => self.shard_bounds.remove(&tenant_id.0),
                };
                ControlResponse::Applied
            }
            ControlCommand::SetCompression { tenant_id, on } => {
                if !*on {
                    self.compressing.remove(&tenant_id.0);
                } else if compression_allowed(self.has_hipaa(*tenant_id)) {
                    self.compressing.insert(tenant_id.0);
                } else {
                    let reason = super::compression::NOT_WITH_HIPAA.to_owned();
                    return ControlResponse::AccessRejected { reason };
                }
                ControlResponse::Applied
            }
            ControlCommand::SetReadStaleness {
                namespace_id,
                max_age_ms,
            } => {
                let ns = namespace_uuid(namespace_id);
                match max_age_ms {
                    Some(ms) => self.staleness.preferences_ms.insert(ns, *ms),
                    None => self.staleness.preferences_ms.remove(&ns),
                };
                ControlResponse::Applied
            }
            ControlCommand::SetWorkloadParams { params, at_ms } => {
                // I-DI9 also fires for workload-param changes:
                // tweaking `avg_file_bytes` or `growth_headroom` can
                // shift `metadata_budget` past the ceiling and
                // overcommit Absolute SmallObject if any tier is
                // Absolute. Same evaluate-then-apply shape.
                if self.catalog.workload == *params {
                    ControlResponse::Applied
                } else {
                    let mut probe = self.catalog.clone();
                    probe.workload = *params;
                    match crate::cluster_control::resolver::compute_cluster_budgets(&probe) {
                        Ok(_) => {
                            self.catalog.workload = *params;
                            self.catalog.policy_revision =
                                self.catalog.policy_revision.saturating_add(1);
                            // #373 item 3: the proposer's stamp (monotone).
                            self.catalog.policy_change_ms =
                                self.catalog.policy_change_ms.max(*at_ms);
                            ControlResponse::Applied
                        }
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "ADR-049 I-DI9: SetWorkloadParams rejected at apply time"
                            );
                            ControlResponse::PolicyRejected {
                                reason: format!("{err}"),
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Put `rights` in the place of those that the change `replaces` set. Two admins
/// who change them at the same time do not undo each other.
fn set_rights(
    all: &mut std::collections::BTreeMap<uuid::Uuid, SealedRecord>,
    of: uuid::Uuid,
    replaces: Option<uuid::Uuid>,
    rights: &SealedRecord,
) -> ControlResponse {
    let now = all.get(&of).map(SealedRecord::set_by);
    // The second: this change, sent again.
    if now != replaces && now != Some(rights.set_by()) {
        let reason = "somebody has changed these rights; look at them again";
        return ControlResponse::AccessRejected {
            reason: reason.to_owned(),
        };
    }
    all.insert(of, rights.clone());
    ControlResponse::Applied
}

/// The shards whose groups begin after `cmd`.
fn shards_made(cmd: &ControlCommand) -> Vec<ShardId> {
    match cmd {
        ControlCommand::CreateNamespace { shards, .. }
        | ControlCommand::MakeNamespace { shards, .. } => {
            shards.iter().map(|s| s.shard_id).collect()
        }
        ControlCommand::PrepareSplit { new_shard_id, .. } => vec![*new_shard_id],
        _ => Vec::new(),
    }
}

fn shard_record_to_snapshot(r: &ShardRecord) -> ShardSnapshot {
    ShardSnapshot {
        shard_id: r.shard_id,
        range_start: r.range_start,
        range_end: r.range_end,
        leader_node: r.leader_node,
        members: r.members.clone(),
        split_from: None,
    }
}

/// Do what can take seconds in the middle of async code. The task that this
/// worker would run next may have just been given the lock of the state, and no
/// other worker takes it over unless this one says that it blocks.
fn may_block(f: impl FnOnce()) {
    use tokio::runtime::{Handle, RuntimeFlavor};
    let flavor = Handle::try_current().map(|here| here.runtime_flavor());
    if matches!(flavor, Ok(RuntimeFlavor::MultiThread)) {
        tokio::task::block_in_place(f);
    } else {
        f();
    }
}

/// openraft state machine implementation for the control-plane group.
///
/// Holds the apply hook so it fires on every node from `apply()` —
/// not only on the leader. That is what makes ADR-033 §4 cluster-
/// wide: a single consensus event drives per-shard Raft group
/// creation on every replica, deterministically and in lockstep
/// with the namespace shard map mutation.
#[derive(Clone)]
pub struct ControlStateMachine {
    pub(crate) inner: Arc<tokio::sync::RwLock<StateMachineInner>>,
    /// Apply hook fired AFTER each command has been applied to
    /// `inner`. `None` for unit tests that don't wire side effects.
    apply_hook: Option<Arc<dyn ApplyHook>>,
    /// Optional metrics: per-replica apply counts, namespace
    /// gauge, apply-hook duration. `None` for unit tests.
    metrics: Option<Arc<super::ClusterControlMetrics>>,
    /// Gateway-readable `NamespaceShardMapStore` kept in lockstep with
    /// the state machine's `namespaces` map. Hydrated on every node's
    /// apply path so the gateway's `shard_map` lookup
    /// (`mem_gateway::route_to_shard`) routes by `hashed_key` range
    /// rather than the namespace's primary `comp.shard_id`.
    ///
    /// Without this wiring the gateway's `shard_map` is `None` in
    /// production and ADR-033 §5 routing is dead code — every write
    /// goes to the single shard `comps.add_namespace` registered.
    /// `None` for unit tests and single-node setups that don't
    /// engage the control plane.
    shard_map: Option<Arc<NamespaceShardMapStore>>,
    /// Where the latest snapshot is kept (as #372 for the log shards).
    /// `None` for an in-memory group.
    snapshot_path: Option<Arc<std::path::PathBuf>>,
    /// ADR-051 rev 2 / D28e: told the hold count after every apply batch
    /// and snapshot install, so the local chunk store's reclaim fence
    /// reads the replicated state. `None` for unit tests.
    reclaim_fence: Option<Arc<kiseki_chunk::ReclaimFence>>,
}

impl ControlStateMachine {
    /// Apply `cmd` with no Raft group.
    #[cfg(test)]
    pub(crate) async fn apply_for_tests(&self, cmd: &ControlCommand) -> ControlResponse {
        self.inner.write().await.apply_command(cmd)
    }

    /// Build a fresh state machine with no apply hook (tests).
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(tokio::sync::RwLock::new(StateMachineInner::new())),
            apply_hook: None,
            metrics: None,
            shard_map: None,
            reclaim_fence: None,
            snapshot_path: None,
        }
    }

    /// Build with an apply hook bound. The hook fires on every node
    /// after each command's state mutation completes — see
    /// [`ApplyHook`] for semantics.
    #[must_use]
    pub fn with_apply_hook(hook: Arc<dyn ApplyHook>) -> Self {
        Self {
            inner: Arc::new(tokio::sync::RwLock::new(StateMachineInner::new())),
            apply_hook: Some(hook),
            metrics: None,
            shard_map: None,
            reclaim_fence: None,
            snapshot_path: None,
        }
    }

    /// Builder: attach the prometheus metrics struct so per-replica
    /// `apply` and `apply_hook_duration` tick.
    #[must_use]
    pub fn with_apply_metrics(mut self, metrics: Arc<super::ClusterControlMetrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Builder: attach the gateway-readable `NamespaceShardMapStore`
    /// so every `CreateNamespace` apply populates it on every node.
    /// This is what makes ADR-033 §5 routing (`route_to_shard` over
    /// `hashed_key` ranges) actually engage in production — without
    /// this wiring the gateway's `shard_map` is `None` and writes
    /// route to the namespace's single primary `comp.shard_id`.
    #[must_use]
    pub fn with_shard_map(mut self, shard_map: Arc<NamespaceShardMapStore>) -> Self {
        self.shard_map = Some(shard_map);
        self
    }

    /// Builder: keep every built or installed snapshot at `path`, and offer it
    /// back after a restart. openraft purges the log behind a snapshot, so
    /// without this the node could not start again.
    #[must_use]
    pub fn with_snapshot_path(mut self, path: std::path::PathBuf) -> Self {
        self.snapshot_path = Some(Arc::new(path));
        self
    }

    /// Builder: tell `fence` the hold count after every apply batch and
    /// snapshot install (ADR-051 rev 2 Alternative C, D28e). Attach
    /// before `Raft::new`: openraft applies on its own clone.
    #[must_use]
    pub fn with_reclaim_fence(mut self, fence: Arc<kiseki_chunk::ReclaimFence>) -> Self {
        self.reclaim_fence = Some(fence);
        self
    }

    /// One active retention hold, if this replica has applied it (I-A7: the
    /// release record's scope).
    pub async fn retention_hold(
        &self,
        hold_id: &str,
    ) -> Option<super::commands::RetentionHoldRecord> {
        self.inner
            .read()
            .await
            .retention_holds
            .get(hold_id)
            .cloned()
    }

    /// ADR-047 R3-13: the requests to force out a node, as this replica has
    /// applied them. Also those whose time is over.
    pub(crate) async fn forced_removals(&self) -> Vec<ForcedRemoval> {
        let inner = self.inner.read().await;
        inner.forced_removals.all().cloned().collect()
    }

    /// I-T4: one access request, as this replica has applied it.
    pub async fn access_request(
        &self,
        request_id: &str,
    ) -> Option<kiseki_control::iam::AccessRequest> {
        self.inner
            .read()
            .await
            .access_requests
            .get(request_id)
            .cloned()
    }

    /// ADR-051 rev 2 / D28e: the active retention holds.
    #[cfg(test)]
    pub async fn retention_holds(
        &self,
    ) -> std::collections::BTreeMap<String, super::commands::RetentionHoldRecord> {
        self.inner.read().await.retention_holds.clone()
    }

    /// Mirror one `ControlCommand` into the gateway-readable
    /// `NamespaceShardMapStore`. Called from `apply` on every node
    /// after the inner state mutation commits, and from
    /// `install_snapshot` on snapshot-driven catch-up.
    ///
    /// Errors are downgraded to `tracing::debug` — by the time we
    /// reach here the consensus log already records the canonical
    /// state, and the local store is a derived projection. Re-apply
    /// on snapshot install repopulates it.
    pub(crate) fn hydrate_shard_map(shard_map: &NamespaceShardMapStore, cmd: &ControlCommand) {
        match cmd {
            ControlCommand::CreateNamespace {
                namespace_id,
                tenant_id,
                shards,
                // Fidelity drives gateway registration via
                // `on_namespace_applied`; the shard map only routes.
                fidelity: _,
            }
            | ControlCommand::MakeNamespace {
                namespace_id,
                tenant_id,
                shards,
                ..
            } => {
                // Use the caller-supplied shards verbatim. The earlier
                // implementation called `create_namespace(...,
                // Some(N))` which invented FRESH shard UUIDs via
                // `compute_shard_ranges` — the shard_map then routed
                // writes to shards that didn't exist locally because
                // the apply hook had registered the per-shard Raft
                // groups under the COMMAND's shard IDs, not the
                // store's freshly-generated ones. Observed on the
                // 2026-05-17 dev compose: every PUT against the new
                // multi-shard "default" namespace returned `shard
                // not found`.
                let ranges: Vec<kiseki_control::shard_topology::ShardRange> = shards
                    .iter()
                    .map(|s| kiseki_control::shard_topology::ShardRange {
                        shard_id: s.shard_id,
                        range_start: s.range_start,
                        range_end: s.range_end,
                        leader_node: s.leader_node,
                        members: s.members.clone(),
                    })
                    .collect();
                match shard_map.register_namespace_with_shards(namespace_id, *tenant_id, ranges) {
                    Ok(_) => {
                        tracing::debug!(
                            namespace_id = %namespace_id,
                            shards = shards.len(),
                            "control-plane apply: shard_map hydrated",
                        );
                    }
                    Err(e) => {
                        // `AlreadyExists` is the expected idempotent
                        // path on replay; anything else means the
                        // local store and state machine have drifted
                        // (impossible without a bug).
                        tracing::debug!(
                            namespace_id = %namespace_id,
                            error = %e,
                            "control-plane apply: shard_map create skipped (already present?)",
                        );
                    }
                }
            }
            ControlCommand::RecordSplit {
                namespace_id,
                source_shard_id,
                new_shard_id,
                midpoint,
                new_leader,
                new_members,
            } => {
                let new = (*new_shard_id, *new_leader, new_members.clone());
                shard_map.record_split(namespace_id, *source_shard_id, *midpoint, new);
            }
            ControlCommand::RecordMerge {
                lower_shard_id,
                upper_shard_id,
                ..
            } => shard_map.record_merge(*lower_shard_id, *upper_shard_id),
            // ADR-049 catalog mutations (`UpsertNodeInventory` /
            // `SetPlacementPolicy` / `SetWorkloadParams`) also don't
            // touch the namespace shard map; they live in
            // `ClusterDeviceCatalog` and are read directly by the
            // resolver + admin RPC.
            ControlCommand::PrepareSplit { .. }
            | ControlCommand::AbandonSplit { .. }
            | ControlCommand::PrepareMerge { .. }
            | ControlCommand::AbandonMerge { .. }
            | ControlCommand::UpsertNodeInventory { .. }
            | ControlCommand::SetPlacementPolicy { .. }
            | ControlCommand::SetWorkloadParams { .. }
            | ControlCommand::SetNodeDraining { .. }
            | ControlCommand::SetNodeEvicted { .. }
            | ControlCommand::SetRetentionHold { .. }
            | ControlCommand::ReleaseRetentionHold { .. }
            | ControlCommand::RecordAccessRequest { .. }
            | ControlCommand::AnswerAccessRequest { .. }
            | ControlCommand::SetClusterProfile { .. }
            | ControlCommand::RecordTenantTags { .. }
            | ControlCommand::RecordAccessKey { .. }
            | ControlCommand::RevokeAccessKey { .. }
            | ControlCommand::SetNamespaceRights { .. }
            | ControlCommand::SetTenantRights { .. }
            | ControlCommand::SetTenantProviders { .. }
            | ControlCommand::SetTenantServices { .. }
            | ControlCommand::ProposeForcedRemoval { .. }
            | ControlCommand::AnswerForcedRemoval { .. }
            | ControlCommand::SetOperationRecords { .. }
            | ControlCommand::SetLongestPin { .. }
            | ControlCommand::SetCompression { .. }
            | ControlCommand::SetQuota { .. }
            | ControlCommand::SetSplitsByItself { .. }
            | ControlCommand::CloseMerged { .. }
            | ControlCommand::SetMaintenance { .. }
            | ControlCommand::SetMergesByItself { .. }
            | ControlCommand::KeepShards { .. }
            | ControlCommand::SetShardBounds { .. }
            | ControlCommand::SetCachePolicy { .. }
            | ControlCommand::RecordKeyShare { .. }
            | ControlCommand::SetCryptoBoundary { .. }
            | ControlCommand::SetAdvisoryPolicy { .. }
            | ControlCommand::RecordKeyCount { .. }
            | ControlCommand::CreateOrganization { .. }
            | ControlCommand::SetReadStaleness { .. } => {}
        }
    }

    /// The shards of splits that were given up. Their ids are never used again.
    pub(crate) async fn given_up_shards(&self) -> std::collections::BTreeSet<uuid::Uuid> {
        self.inner.read().await.given_up_shards.clone()
    }

    #[cfg(test)]
    pub(crate) async fn given_up_for_tests(&self, shard: kiseki_common::ids::ShardId) {
        self.inner.write().await.given_up_shards.insert(shard.0);
    }

    #[cfg(test)]
    pub(crate) async fn merged_for_tests(&self, lower: ShardId, into: ShardId) {
        let mut inner = self.inner.write().await;
        let mut merged = inner.merged_shards.values().next().unwrap().clone();
        merged.record.shard_id = lower;
        merged.into = into;
        inner.merged_shards.insert(lower.0, merged);
    }

    /// What each node said last that it has under system keys that are being retired.
    pub async fn key_counts(&self) -> KeyCounts {
        self.inner.read().await.key_counts.clone()
    }

    /// Where the policies of the advisory service are, for as long as the node runs.
    pub(crate) async fn advisory_policies(&self) -> Arc<ArcSwap<Policies>> {
        Arc::clone(&self.inner.read().await.advisory)
    }

    /// ADR-058: whose the S3 access key `id` is, if there is one.
    pub(crate) async fn access_key_tenant(&self, id: &str) -> Option<OrgId> {
        let inner = self.inner.read().await;
        inner.access_keys.get(id).map(|key| key.tenant)
    }

    /// ADR-058: `tenant`'s S3 access keys, by id.
    pub(crate) async fn access_keys_of(
        &self,
        tenant: OrgId,
    ) -> Vec<kiseki_control::access_keys::AccessKey> {
        let inner = self.inner.read().await;
        let own = inner.access_keys.iter();
        let own = own.filter(|(_, key)| key.tenant == tenant);
        let keys = own.map(|(id, key)| kiseki_control::access_keys::AccessKey {
            id: id.clone(),
            issued_ms: key.issued_ms,
        });
        keys.collect()
    }

    /// ADR-059 D8: whose `namespace` is, and the rights that were set for it.
    pub(crate) async fn namespace_rights(
        &self,
        namespace: NamespaceId,
    ) -> (Option<OrgId>, Option<SealedRecord>) {
        let inner = self.inner.read().await;
        let rights = inner.rights.namespaces.get(&namespace.0);
        (inner.namespace_tenant(namespace), rights.cloned())
    }

    /// ADR-059 D6: the namespaces of `tenant` that a requester made, each with what it is
    /// called and the rights that somebody set.
    pub(crate) async fn namespace_names(
        &self,
        tenant: OrgId,
    ) -> Vec<(NamespaceId, SealedRecord, Option<SealedRecord>)> {
        let inner = self.inner.read().await;
        let names = inner.rights.names.iter();
        let names = names.map(|(id, name)| (NamespaceId(*id), name));
        names
            .filter(|(id, _)| inner.namespace_tenant(*id) == Some(tenant))
            .map(|(id, name)| {
                let rights = inner.rights.namespaces.get(&id.0);
                (id, name.clone(), rights.cloned())
            })
            .collect()
    }

    /// The change that made `namespace`, if a requester did.
    pub(crate) async fn namespace_made_by(&self, namespace: NamespaceId) -> Option<uuid::Uuid> {
        let inner = self.inner.read().await;
        let name = inner.rights.names.get(&namespace.0);
        name.map(SealedRecord::set_by)
    }

    /// ADR-059 D8: the settings of `tenant`.
    pub(crate) async fn tenant_rights(&self, tenant: OrgId) -> Option<SealedRecord> {
        let inner = self.inner.read().await;
        inner.rights.tenants.get(&tenant.0).cloned()
    }

    /// The tenants that have an identity provider, or had one, and the last change to it.
    pub(crate) async fn tenants_with_providers(&self) -> Vec<(OrgId, uuid::Uuid)> {
        let inner = self.inner.read().await;
        let all = inner.rights.providers.iter();
        all.map(|(id, set)| (OrgId(*id), set.set_by())).collect()
    }

    /// ADR-059 D3: what people of `tenant` get Kerberos tickets for.
    pub(crate) async fn tenant_services(&self, tenant: OrgId) -> Vec<(uuid::Uuid, SealedRecord)> {
        let inner = self.inner.read().await;
        let of = inner.rights.services.get(&tenant.0).into_iter().flatten();
        of.map(|(id, service)| (*id, service.clone())).collect()
    }

    /// ADR-059 D2: the identity providers of `tenant`, if it ever had one.
    pub(crate) async fn tenant_providers(&self, tenant: OrgId) -> Option<SealedRecord> {
        let inner = self.inner.read().await;
        inner.rights.providers.get(&tenant.0).cloned()
    }

    /// `I-A8`: all tenants to which HIPAA applies, by their own tag or by that of a namespace.
    pub(crate) async fn hipaa_tenants(&self) -> Vec<OrgId> {
        use kiseki_composition::namespace::ComplianceTag::Hipaa;
        let inner = self.inner.read().await;
        let tags = inner.staleness.tenant_tags.iter();
        let own = tags.filter(|(_, tags)| tags.contains(&Hipaa));
        let namespaces = inner.namespaces.values();
        let theirs = namespaces.filter(|n| n.fidelity.compliance_tags.contains(&Hipaa));
        let all = own.map(|(id, _)| *id).chain(theirs.map(|n| n.tenant_id.0));
        let all: std::collections::BTreeSet<_> = all.collect();
        all.into_iter().map(OrgId).collect()
    }

    /// `I-T2`: what bounds how much `tenant` has, and where that is counted. `None`: nothing does.
    ///
    /// Each write asks this, and to work it out goes through every namespace of the cluster.
    /// So it is kept until the next change of anything.
    pub(crate) async fn capacity_of(&self, tenant: OrgId) -> Option<Arc<CapacityTerms>> {
        let inner = self.inner.read().await;
        if !inner.quotas.bounds_capacity_of(tenant) {
            return None;
        }
        if let Some(kept) = inner.capacity_kept.lock().get(&tenant.0) {
            return Some(Arc::clone(kept));
        }
        let terms = Arc::new(CapacityTerms {
            limit: inner.quotas.holds(tenant).capacity,
            namespaces: inner.capacity_terms(tenant),
        });
        let mut kept = inner.capacity_kept.lock();
        kept.insert(tenant.0, Arc::clone(&terms));
        Some(terms)
    }

    /// What is set of `whose`. `None`: the tenant has no such namespace.
    pub(crate) async fn quota_of(&self, whose: Whose) -> Option<Limits> {
        let inner = self.inner.read().await;
        match whose {
            Whose::Namespace(tenant, ns) if inner.namespace_tenant(ns) != Some(tenant) => None,
            _ => Some(inner.quotas.of(whose)),
        }
    }

    /// What is set for `tenant`: the ceiling, its own, and all that it has.
    pub(crate) async fn quotas_of(
        &self,
        tenant: OrgId,
    ) -> (Limits, Limits, Vec<NamespaceCapacity>) {
        let inner = self.inner.read().await;
        let of = |whose| inner.quotas.of(whose);
        let (ceiling, own) = (of(Whose::Ceiling(tenant)), of(Whose::Tenant(tenant)));
        (ceiling, own, inner.capacity_terms(tenant))
    }

    /// How many operations a second `tenant` may ask for. `None`: as many as it likes.
    pub(crate) async fn rates_of(&self, tenant: OrgId) -> Option<Ops> {
        let holds = self.inner.read().await.quotas.holds(tenant);
        let (data, metadata) = (holds.data_ops, holds.metadata_ops);
        (data != 0 || metadata != 0).then_some(Ops { data, metadata })
    }

    /// Whether anybody has set a quota.
    pub(crate) async fn has_quotas(&self) -> bool {
        !self.inner.read().await.quotas.is_empty()
    }

    pub(crate) async fn quota_ceilings(&self) -> Vec<(OrgId, Limits)> {
        self.inner.read().await.quotas.ceilings()
    }

    /// Whether a retention hold is on `namespace` or on its `tenant`. Where HIPAA applies the
    /// tag makes one (ADR-010 §2).
    pub(crate) async fn is_held(&self, tenant: OrgId, namespace: NamespaceId) -> bool {
        use super::commands::RetentionHoldScope as Scope;
        use kiseki_composition::namespace::ComplianceTag::Hipaa;
        let inner = self.inner.read().await;
        // An old entry may have it under its bucket.
        let by_bucket = || {
            let mut all = inner.namespaces.iter();
            all.find(|(named, _)| namespace_uuid(named) == namespace.0)
        };
        let own = inner.namespaces.get(&namespace.0.to_string());
        let own = own.or_else(|| by_bucket().map(|(_, n)| n));
        let own = own.is_some_and(|n| n.fidelity.compliance_tags.contains(&Hipaa));
        let mut holds = inner.retention_holds.values().map(|hold| &hold.scope);
        own || inner.has_hipaa(tenant)
            || holds.any(|on| match on {
                Scope::Org(of) => *of == tenant,
                Scope::Namespace(named) => namespace_uuid(named) == namespace.0,
            })
    }

    /// ADR-010 §3: the namespaces of `tenant`, by whether a compliance tag,
    /// its own or the tenant's, implies retention, and whether a retention hold
    /// is on it or on the tenant. One that was set lasts until it is released. HIPAA makes one by
    /// itself, which answers for HIPAA only (T1).
    pub(crate) async fn retention_of(
        &self,
        tenant: OrgId,
    ) -> Vec<kiseki_proto::v1::NamespacesByRetention> {
        use super::commands::RetentionHoldScope as Scope;
        use kiseki_composition::namespace::ComplianceTag as Tag;
        let implies = Tag::implies_retention;
        let inner = self.inner.read().await;
        let holds = || inner.retention_holds.values().map(|hold| &hold.scope);
        let all_held = holds().any(|on| matches!(on, Scope::Org(o) if *o == tenant));
        let held: std::collections::BTreeSet<_> = holds()
            .filter_map(|on| match on {
                Scope::Namespace(named) => Some(namespace_uuid(named)),
                Scope::Org(_) => None,
            })
            .collect();
        let tags = inner.staleness.tenant_tags.get(&tenant.0);
        let other = |tag: &Tag| implies(tag) && *tag != Tag::Hipaa;
        let all_implied = tags.is_some_and(|tags| tags.iter().any(implies));
        let all_other = tags.is_some_and(|tags| tags.iter().any(other));
        let made = inner.namespaces.iter().map(|(name, n)| {
            let own = &n.fidelity.compliance_tags;
            let own = (own.iter().any(implies), own.iter().any(other));
            (namespace_uuid(name), n.tenant_id, own)
        });
        let first = (
            bootstrap_namespace().0,
            BOOTSTRAP_NAMESPACE.1,
            (false, false),
        );
        let mut alike = std::collections::BTreeMap::new();
        for (id, _, (own, other)) in made.chain([first]).filter(|(_, of, _)| *of == tenant) {
            let retained = own || all_implied;
            let set = all_held || held.contains(&id);
            let by_tag = !set && retained && !(other || all_other);
            let kind = (retained, set || by_tag, by_tag);
            alike.entry(kind).or_insert((0, id)).0 += 1;
        }
        let told =
            |((retention_implied, hold_active, held_by_tag), (count, example)): (_, (u64, _))| {
                kiseki_proto::v1::NamespacesByRetention {
                    retention_implied,
                    hold_active,
                    count,
                    example: uuid::Uuid::to_string(&example),
                    held_by_tag,
                }
            };
        alike.into_iter().map(told).collect()
    }

    /// I-K9: what bounds the age of a read of `namespace`, which is
    /// `tenant`'s: its preference, and whether HIPAA applies to it, by its own
    /// tag or by its organisation's. One this node has not heard of is held to
    /// the strictest: its creation, with its tags, may be on its way.
    pub async fn staleness_terms(
        &self,
        namespace: NamespaceId,
        tenant: OrgId,
    ) -> kiseki_gateway::mem_gateway::StalenessTerms {
        use kiseki_composition::namespace::ComplianceTag::Hipaa;
        let inner = self.inner.read().await;
        let own = inner.namespaces.get(&namespace.0.to_string());
        if own.is_none() && namespace != bootstrap_namespace() {
            return kiseki_gateway::mem_gateway::StalenessTerms::UNKNOWN;
        }
        let org = inner.staleness.tenant_tags.get(&tenant.0);
        kiseki_gateway::mem_gateway::StalenessTerms {
            preference_ms: inner.staleness.preferences_ms.get(&namespace.0).copied(),
            longest_pin_ms: inner.staleness.longest_pins_ms.get(&namespace.0).copied(),
            has_hipaa: own.is_some_and(|n| n.fidelity.compliance_tags.contains(&Hipaa))
                || org.is_some_and(|tags| tags.contains(&Hipaa)),
        }
    }

    /// `I-K14`: whether what `tenant` writes to `namespace` is compressed. Not where HIPAA applies
    /// to either, also if the tag came after the tenant's admin had turned it on, and not in a
    /// namespace that this node does not know: its tags are not known either.
    pub(crate) async fn compresses(&self, namespace: NamespaceId, tenant: OrgId) -> bool {
        use kiseki_composition::namespace::ComplianceTag::Hipaa;
        let inner = self.inner.read().await;
        if !inner.compressing.contains(&tenant.0)
            || inner.namespace_tenant(namespace) != Some(tenant)
        {
            return false;
        }
        let own = inner.namespaces.get(&namespace.0.to_string());
        let own = own.is_some_and(|n| n.fidelity.compliance_tags.contains(&Hipaa));
        compression_allowed(own || inner.has_hipaa(tenant))
    }

    /// What `tenant`'s admin has set, and whether HIPAA applies to all that it has.
    pub(crate) async fn compression_of(&self, tenant: OrgId) -> (bool, bool) {
        let inner = self.inner.read().await;
        (
            inner.compressing.contains(&tenant.0),
            inner.has_hipaa(tenant),
        )
    }

    /// `I-NG6c`: whether a client of `tenant` may get the keys of chunks in `namespace`.
    pub(crate) async fn client_decrypts(&self, namespace: NamespaceId, tenant: OrgId) -> bool {
        let inner = self.inner.read().await;
        let set = inner.crypto_boundaries.get(&namespace.0);
        set.is_some_and(|set| set.trusted)
            && inner.namespace_tenant(namespace) == Some(tenant)
            && inner.against_keys(tenant).is_none()
    }

    /// What is set for `namespace`. `None`: there is no such namespace.
    pub(crate) async fn crypto_boundary_of(&self, namespace: NamespaceId) -> Option<Shown> {
        let inner = self.inner.read().await;
        let tenant = inner.namespace_tenant(namespace)?;
        let set = inner.crypto_boundaries.get(&namespace.0).copied();
        Some(Shown {
            tenant,
            set: set.unwrap_or_default(),
            against: inner.against_keys(tenant),
        })
    }

    /// See [`ControlSnapshot::key_shares`].
    pub(crate) async fn key_shares(&self, tenant: OrgId) -> Vec<KeyShare> {
        let inner = self.inner.read().await;
        inner.key_shares.get(&tenant.0).cloned().unwrap_or_default()
    }

    /// `I-CC9`: what clients may keep on their disks.
    pub(crate) async fn cache_policies(&self) -> CachePolicies {
        self.inner.read().await.cache.clone()
    }

    /// Whether a client of `tenant` may keep what it reads in `namespace` (ADR-031 §12 K4). A
    /// namespace that this node does not know, or that is another tenant's, is held to the
    /// strictest, and nobody learns that it is there.
    pub(crate) async fn may_keep(&self, tenant: OrgId, namespace: NamespaceId) -> bool {
        use kiseki_composition::namespace::ComplianceTag::Hipaa;
        let inner = self.inner.read().await;
        let made = inner.namespaces.get(&namespace.0.to_string());
        let has_hipaa = inner.has_hipaa(tenant)
            || made.is_some_and(|made| made.fidelity.compliance_tags.contains(&Hipaa));
        let records = &inner.operation_records;
        // One from a cache leaves no record (I-NG7).
        let recorded =
            records.first(tenant) || records.reads(tenant) || records.reads_in(namespace);
        inner.namespace_tenant(namespace) == Some(tenant)
            && !has_hipaa
            && !recorded
            && inner.cache.in_force(Some(tenant)).keeps()
    }

    /// `I-L13`: which shards of `namespace` the tenant's admin wants to keep, if that is set.
    /// `None`: `tenant` has no such namespace.
    pub(crate) async fn kept_shards(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
    ) -> Option<Option<u8>> {
        let inner = self.inner.read().await;
        let is_theirs = inner.namespace_tenant(namespace) == Some(tenant);
        is_theirs.then(|| inner.merging.kept(namespace))
    }

    /// `I-L10`: with how many shards the buckets begin that `tenant`'s admin makes.
    pub(crate) async fn shard_bounds(&self, tenant: OrgId) -> Option<Bounds> {
        self.inner.read().await.shard_bounds.get(&tenant.0).copied()
    }

    /// `I-V4`: how long a read pin of `namespace` may last, if anything is set. `None`:
    /// `tenant` has no such namespace.
    pub(crate) async fn longest_pin(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
    ) -> Option<Option<u64>> {
        let inner = self.inner.read().await;
        let own = inner.namespace_tenant(namespace) == Some(tenant);
        let longest = inner.staleness.longest_pins_ms.get(&namespace.0);
        own.then(|| longest.copied())
    }

    /// `I-NG7`: what holds for the records of `tenant`.
    pub(crate) async fn records_settings(&self, tenant: OrgId) -> RecordsSettings {
        let inner = self.inner.read().await;
        let switches = &inner.operation_records;
        let own = |ns: &NamespaceId| inner.namespace_tenant(*ns) == Some(tenant);
        RecordsSettings {
            first: switches.first(tenant),
            reads: switches.reads(tenant),
            reads_in: switches.namespaces().filter(own).collect(),
            hipaa: inner.has_hipaa(tenant),
        }
    }

    /// Whether every operation of `tenant` has to be recorded first, and whether all its
    /// reads are.
    pub(crate) async fn records_wanted(&self, tenant: OrgId) -> (bool, bool) {
        let inner = self.inner.read().await;
        let switches = &inner.operation_records;
        let (first, reads) = (switches.first(tenant), switches.reads(tenant));
        (first, first || reads || inner.has_hipaa(tenant))
    }

    /// Whether the switch for the reads in `namespace` is on.
    pub(crate) async fn reads_are_recorded_in(&self, namespace: NamespaceId) -> bool {
        let inner = self.inner.read().await;
        inner.operation_records.reads_in(namespace)
    }

    /// ADR-035 §2 / #342: the nodes currently draining (evicted ones
    /// included).
    pub async fn draining_nodes(&self) -> std::collections::BTreeSet<NodeId> {
        self.inner.read().await.draining_nodes.clone()
    }

    /// The cluster's recorded deployment profile, if any.
    pub async fn cluster_profile(&self) -> Option<String> {
        self.inner.read().await.cluster_profile.clone()
    }

    /// ADR-035 phase 3: the evicted nodes.
    pub async fn evicted_nodes(&self) -> std::collections::BTreeSet<NodeId> {
        self.inner.read().await.evicted_nodes.clone()
    }

    /// Snapshot of the full state — for tests and read-side admin RPCs.
    #[allow(dead_code)] // exposed for future read-side admin RPCs
    pub async fn snapshot(&self) -> ControlSnapshot {
        self.inner.read().await.image()
    }

    /// Read-only catalog snapshot — used by the ADR-049 resolver,
    /// admin RPCs, and observability gauges; avoids cloning the
    /// whole `ControlSnapshot` when only the catalog is needed.
    #[allow(dead_code)]
    pub async fn catalog(&self) -> ClusterDeviceCatalog {
        let inner = self.inner.read().await;
        inner.catalog.clone()
    }

    /// Where `source` lives, for naming a split's namespace (D41 architect
    /// verdict). The same function apply checks the claim against.
    pub async fn split_owner(&self, source: ShardId) -> ShardOwner {
        self.inner.read().await.owner_of(source)
    }

    /// `I-L12`: the shards of the namespace that has `shard`, which is one of them.
    pub(crate) async fn namespace_shards(&self, shard: ShardId) -> Vec<ShardId> {
        let inner = self.inner.read().await;
        let mut maps = inner.namespaces.values();
        let map = maps.find(|m| m.shards.iter().any(|s| s.shard_id == shard));
        map.map_or_else(
            || vec![shard],
            |m| m.shards.iter().map(|s| s.shard_id).collect(),
        )
    }

    /// I-L17: where `source` is split. By the map: the range that its log
    /// knows contains the map's, and can be larger.
    pub(crate) async fn split_midpoint(&self, source: ShardId) -> Option<[u8; 32]> {
        self.inner.read().await.shard_record(source)?.midpoint()
    }

    /// I-L17: the split of `source` that is in progress.
    pub async fn prepared_split(&self, source: ShardId) -> Option<PreparedSplit> {
        let inner = self.inner.read().await;
        inner.prepared_splits.get(&source.0).cloned()
    }

    /// The shards as they are now, and what is under way with them.
    pub(crate) async fn topology(&self) -> Topology {
        let inner = self.inner.read().await;
        let namespaces = inner.namespaces.values();
        Topology {
            namespaces: namespaces
                .map(|ns| (ns.namespace_id.clone(), ns.tenant_id, ns.shards.clone()))
                .collect(),
            splits: inner.prepared_splits.values().cloned().collect(),
            merges: inner.prepared_merges.values().cloned().collect(),
            merged_in: inner
                .merged_shards
                .values()
                .map(|m| m.namespace_id.clone())
                .collect(),
            draining: inner.draining_nodes.iter().copied().collect(),
            evicted: inner.evicted_nodes.iter().copied().collect(),
            by_itself: inner.by_itself,
            merging: inner.merging.clone(),
            nodes: inner.nodes_there(),
        }
    }

    /// Whether nothing has the id `shard`, or had it.
    pub(crate) async fn is_new_shard(&self, shard: ShardId) -> bool {
        self.inner.read().await.is_new(shard)
    }

    /// Call `f` with each shard that a split is about to make. None of the
    /// splits is given up meanwhile.
    pub(crate) async fn for_each_prepared(&self, mut f: impl FnMut(ShardId)) {
        let inner = self.inner.read().await;
        inner.prepared_splits.values().for_each(|p| f(p.new));
    }

    /// The shards that are in a map or merged, and the splits in progress, at
    /// one moment.
    pub(crate) async fn shards_and_splits(&self) -> (Vec<ShardId>, Vec<PreparedSplit>) {
        let inner = self.inner.read().await;
        let mapped = inner.namespaces.values().flat_map(|ns| &ns.shards);
        let merged = inner.merged_shards.values().map(|m| &m.record);
        let shards = mapped.chain(merged).map(|s| s.shard_id).collect();
        (shards, inner.prepared_splits.values().cloned().collect())
    }

    /// The shards that are in a map.
    pub(crate) async fn mapped_shards(&self) -> Vec<ShardId> {
        let inner = self.inner.read().await;
        let mapped = inner.namespaces.values().flat_map(|ns| &ns.shards);
        mapped.map(|s| s.shard_id).collect()
    }

    /// I-L17: the splits in progress.
    pub async fn prepared_splits(&self) -> Vec<PreparedSplit> {
        let inner = self.inner.read().await;
        inner.prepared_splits.values().cloned().collect()
    }

    /// The tenant that owns the namespace `named` by its id or, as S3 does,
    /// by the bucket name the id is derived from (I-A7: whose trail an action
    /// on it belongs in). `None` if the control plane knows no such namespace.
    pub async fn namespace_tenant(&self, named: &str) -> Option<OrgId> {
        let id = namespace_uuid(named);
        let inner = self.inner.read().await;
        let by_name = [named, &id.to_string()]
            .iter()
            .find_map(|n| inner.namespaces.get(*n));
        // An old entry may have it under its bucket.
        let old = || {
            inner
                .namespaces
                .iter()
                .find(|(n, _)| namespace_uuid(n) == id)
        };
        if let Some(ns) = by_name.or_else(|| old().map(|(_, ns)| ns)) {
            return Some(ns.tenant_id);
        }
        (id == bootstrap_namespace().0).then_some(BOOTSTRAP_NAMESPACE.1)
    }

    /// Get a single namespace's shard map. `None` if the namespace
    /// has not been created via `CreateNamespace` yet.
    pub async fn namespace(&self, namespace_id: &str) -> Option<NamespaceShardMapSnapshot> {
        let inner = self.inner.read().await;
        inner.namespaces.get(namespace_id).cloned()
    }
}

impl Default for ControlStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl RaftSnapshotBuilder<C> for ControlStateMachine {
    async fn build_snapshot(&mut self) -> Result<SnapshotOf<C>, io::Error> {
        let inner = self.inner.read().await;
        let snap = inner.image();
        let data = serde_json::to_vec(&snap).map_err(io::Error::other)?;
        let snapshot_id = format!(
            "snap-{}",
            inner
                .last_applied_log
                .as_ref()
                .map_or(0, openraft::LogId::index)
        );
        let meta = SnapshotMetaOf::<C> {
            last_log_id: inner.last_applied_log,
            last_membership: inner.last_membership.clone(),
            snapshot_id,
        };
        drop(inner);
        // On disk before openraft may purge the log behind it. A failed
        // write fails the build, so nothing is purged.
        if let Some(ref path) = self.snapshot_path {
            kiseki_raft::snapshot_file::persist_snapshot::<C>(path, &meta, &data)?;
        }
        Ok(openraft::storage::Snapshot {
            meta,
            snapshot: Cursor::new(data),
        })
    }
}

/// The commands that made the shards which are open by `snap`. A shard that a split made is not
/// among them: it is split off again.
fn creations(snap: &ControlSnapshot) -> Vec<ControlCommand> {
    let creations = snap.namespaces.iter().map(|(ns_id, ns_snap)| {
        let merged = snap.merged_shards.values();
        let merged = merged.filter(|m| m.namespace_id == *ns_id);
        let shards = ns_snap.shards.iter().chain(merged.map(|m| &m.record));
        let shards = shards.filter(|s| s.split_from.is_none());
        let shards = shards.map(|s| ShardRecord {
            shard_id: s.shard_id,
            range_start: s.range_start,
            range_end: s.range_end,
            leader_node: s.leader_node,
            members: s.members.clone(),
        });
        ControlCommand::CreateNamespace {
            namespace_id: ns_id.clone(),
            tenant_id: ns_snap.tenant_id,
            shards: shards.collect(),
            fidelity: ns_snap.fidelity.clone(),
        }
    });
    creations.collect()
}

impl RaftStateMachine<C> for ControlStateMachine {
    type SnapshotBuilder = Self;

    async fn applied_state(
        &mut self,
    ) -> Result<(Option<LogIdOf<C>>, StoredMembershipOf<C>), io::Error> {
        let inner = self.inner.read().await;
        Ok((inner.last_applied_log, inner.last_membership.clone()))
    }

    #[tracing::instrument(skip(self, entries), level = "debug")]
    async fn apply<Strm>(&mut self, mut entries: Strm) -> Result<(), io::Error>
    where
        Strm: futures::Stream<Item = Result<EntryResponder<C>, io::Error>> + Unpin + OptionalSend,
    {
        // Collect (cmd, responder) pairs so the inner-state mutex
        // is dropped before firing the apply hook. Some hook impls
        // (e.g. `ShardStoreApplyHook`) call into `RaftShardStore`
        // which spawns its own runtime threads — keeping the inner
        // lock held across them would serialize all subsequent
        // applies behind the heaviest one. Empirically that's
        // ~50-200 ms per `create_shard`, enough to stall heartbeat
        // replication.
        let mut hook_dispatch: Vec<ControlCommand> = Vec::new();
        // What is in maintenance afterwards, if that was set.
        let (mut set_maintenance, mut maintenance) = (false, None);
        let mut made: Vec<(ShardId, BTreeMap<u64, kiseki_raft::DiskId>)> = Vec::new();
        let namespaces_after: usize;
        {
            let mut inner = self.inner.write().await;
            while let Some((entry, responder)) = entries.try_next().await? {
                inner.last_applied_log = Some(entry.log_id);
                let response = match &entry.payload {
                    EntryPayload::Blank => ControlResponse::Applied,
                    EntryPayload::Normal(cmd) => {
                        let (r, dispatch) = inner.apply_outcome(cmd);
                        if let Some(m) = self.metrics.as_ref() {
                            m.record_apply(super::ClusterControlMetrics::op_label(cmd));
                        }
                        // I-N1: a drain change for an evicted node was a
                        // no-op above; the hook must not act on it either
                        // (a cancel would un-exclude the node).
                        let evicted_noop = matches!(
                            cmd,
                            ControlCommand::SetNodeDraining { node_id, .. }
                                if inner.evicted_nodes.contains(node_id)
                        );
                        if dispatch && !evicted_noop {
                            for shard in shards_made(cmd) {
                                let nodes = inner.last_membership.nodes();
                                let disks = nodes.filter_map(|(id, n)| Some((*id, n.disk?)));
                                let disks: BTreeMap<_, _> = disks.collect();
                                inner.shard_disks.insert(shard.0, disks.clone());
                                made.push((shard, disks));
                            }
                            set_maintenance |= matches!(cmd, ControlCommand::SetMaintenance { .. });
                            hook_dispatch.push(cmd.clone());
                        }
                        r
                    }
                    EntryPayload::Membership(mem) => {
                        inner.last_membership =
                            openraft::StoredMembership::new(Some(entry.log_id), mem.clone());
                        ControlResponse::Applied
                    }
                };
                if let Some(responder) = responder {
                    responder.send(response);
                }
            }
            namespaces_after = inner.namespaces.len();
            if set_maintenance {
                maintenance = Some(inner.maintenance.clone());
            }
            if let Some(fence) = self.reclaim_fence.as_ref() {
                fence.set_held(inner.reasons_to_free_nothing());
                // After `held`: the fence reopens for an appended entry
                // only once its holds are counted.
                if let Some(id) = inner.last_applied_log.as_ref() {
                    fence.set_applied(openraft::log_id::RaftLogId::index(id));
                }
            }
        }
        // Update the namespace gauge once per apply batch; the
        // value is replicated to every node so the gauge is
        // identical across the cluster once consensus converges.
        if let Some(m) = self.metrics.as_ref() {
            m.namespaces
                .set(i64::try_from(namespaces_after).unwrap_or(i64::MAX));
        }
        // ADR-033 §5: keep the gateway-readable shard map in lockstep
        // with the state machine. Runs on every node so the gateway's
        // `route_to_shard` lookup hits a populated map regardless of
        // which node fields the request. Idempotent against replay
        // (already-existing → `AlreadyExists` is swallowed below).
        // Before the hook, which registers a namespace with the gateway:
        // without its map the gateway cannot route a write. A split is the
        // other way round: the hook waits until the new shard is open.
        let map = |cmd: &ControlCommand| {
            if let Some(shard_map) = self.shard_map.as_ref() {
                Self::hydrate_shard_map(shard_map.as_ref(), cmd);
            }
        };
        // Apply hook fires AFTER state mutation. Each method on
        // `ApplyHook` is contracted to be safe against replay
        // (idempotent) and to do its own background spawning when
        // the work is slow — that contract is what keeps openraft's
        // apply task moving through subsequent entries promptly.
        if let Some(hook) = self.apply_hook.as_ref() {
            for (shard, disks) in &made {
                hook.on_shard_disks(*shard, disks);
            }
        }
        if let (Some(hook), Some(now)) = (self.apply_hook.as_ref(), &maintenance) {
            hook.on_maintenance(now);
        }
        for cmd in &hook_dispatch {
            let split = matches!(cmd, ControlCommand::RecordSplit { .. });
            if !split {
                map(cmd);
            }
            if let Some(hook) = self.apply_hook.as_ref() {
                let op = super::ClusterControlMetrics::op_label(cmd);
                let started = std::time::Instant::now();
                let _span = tracing::debug_span!(
                    "cluster_control.apply_hook",
                    op,
                    cmd = %cmd,
                )
                .entered();
                may_block(|| {
                    super::store::OpenRaftControlStore::dispatch_hook(hook.as_ref(), cmd);
                });
                if let Some(m) = self.metrics.as_ref() {
                    m.record_hook_duration(op, started.elapsed());
                }
            }
            if split {
                map(cmd);
            }
        }
        Ok(())
    }

    async fn begin_receiving_snapshot(
        &mut self,
    ) -> Result<<C as openraft::RaftTypeConfig>::SnapshotData, io::Error> {
        Ok(Cursor::new(Vec::new()))
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMetaOf<C>,
        snapshot: <C as openraft::RaftTypeConfig>::SnapshotData,
    ) -> Result<(), io::Error> {
        let data = snapshot.into_inner();
        let snap: ControlSnapshot = serde_json::from_slice(&data)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        // openraft purges the log up to an installed snapshot, so it must be
        // on disk before the install is acknowledged.
        if let Some(ref path) = self.snapshot_path {
            kiseki_raft::snapshot_file::persist_snapshot::<C>(path, meta, &data)?;
        }
        let creations = creations(&snap);
        let maps = snap.namespaces.values();
        let maps = maps.map(NamespaceShardMapSnapshot::to_topology);
        let maps: Vec<NamespaceShardMap> = maps.collect();
        let children = super::splits::children(&snap);
        let closed = snap.closed_shards.clone();
        let reserved = snap.prepared_splits.values().map(|p| p.new);
        let reserved: Vec<ShardId> = reserved.collect();
        let draining = snap.draining_nodes.clone();
        // The state first, as in `apply`: while a node boots, the runtime
        // attaches the hook's parts and then reads this state, so whatever
        // the hook misses it finds here.
        let given_up: Vec<ShardId>;
        {
            let mut inner = self.inner.write().await;
            let mut before: Vec<ShardId> = inner.prepared_splits.values().map(|p| p.new).collect();
            before.retain(|new| snap.given_up_shards.contains(&new.0));
            given_up = before;
            inner.given_up_shards = snap.given_up_shards;
            inner.namespaces = snap.namespaces;
            inner.catalog = snap.catalog;
            inner.draining_nodes = snap.draining_nodes;
            inner.evicted_nodes = snap.evicted_nodes;
            inner.retention_holds = snap.retention_holds;
            inner.access_requests = snap.access_requests;
            inner.staleness = snap.staleness;
            inner.prepared_splits = snap.prepared_splits;
            inner.prepared_merges = snap.prepared_merges;
            inner.merged_shards = snap.merged_shards;
            inner.shard_disks.clone_from(&snap.shard_disks);
            inner.access_keys.clone_from(&snap.access_keys);
            inner.rights.clone_from(&snap.rights);
            inner.forced_removals = snap.forced_removals;
            inner.operation_records = snap.operation_records;
            inner.advisory.store(Arc::new(snap.advisory));
            inner.key_counts = snap.key_counts;
            inner.compressing = snap.compressing;
            inner.quotas = snap.quotas;
            inner.by_itself = snap.by_itself;
            inner.closed_shards = snap.closed_shards;
            inner.maintenance.clone_from(&snap.maintenance);
            inner.merging = snap.merging;
            inner.key_shares = snap.key_shares;
            inner.crypto_boundaries = snap.crypto_boundaries;
            inner.organizations = snap.organizations;
            inner.shard_bounds = snap.shard_bounds;
            inner.cache = snap.cache;
            inner.capacity_kept.get_mut().clear();
            inner.cluster_profile = snap.cluster_profile;
            if let Some(fence) = self.reclaim_fence.as_ref() {
                fence.set_held(inner.reasons_to_free_nothing());
                if let Some(id) = meta.last_log_id.as_ref() {
                    fence.set_applied(openraft::log_id::RaftLogId::index(id));
                }
            }
            inner.last_applied_log = meta.last_log_id;
            inner.last_membership = meta.last_membership.clone();
        }
        // No command behind the snapshot is applied here any more, so what
        // applying one does on this node happens now: the shard maps (or no
        // write can be routed), then the shards' Raft groups and the
        // namespaces (GH #192, with their full fidelity, PR #232). All of it
        // is idempotent.
        if let Some(shard_map) = self.shard_map.as_ref() {
            for map in maps {
                shard_map.install(map);
            }
        }
        if let Some(hook) = self.apply_hook.as_ref() {
            may_block(|| {
                for (shard, disks) in &snap.shard_disks {
                    hook.on_shard_disks(ShardId(*shard), disks);
                }
                // Before the shards that were split off from one of them.
                for (shard, closed) in &closed {
                    hook.on_close_merged(ShardId(*shard), &closed.left);
                }
                for cmd in &creations {
                    super::store::OpenRaftControlStore::dispatch_hook(hook.as_ref(), cmd);
                }
                // I-L17: parents first, then what is being split.
                for (parent, new, members) in &children {
                    hook.on_shard_members(*new, members);
                    hook.on_prepare_split(*parent, *new);
                }
                for (_, new, _) in children.iter().filter(|c| !reserved.contains(&c.1)) {
                    hook.on_record_split(*new);
                }
                for new in given_up {
                    hook.on_abandon_split(new);
                }
                // #342: a node catching up by snapshot learns the draining set.
                hook.on_draining_nodes(&draining);
                hook.on_maintenance(&snap.maintenance);
            });
        }
        Ok(())
    }

    async fn get_current_snapshot(&mut self) -> Result<Option<SnapshotOf<C>>, io::Error> {
        let inner = self.inner.read().await;
        let Some(ref last) = inner.last_applied_log else {
            // An empty machine is a restart: openraft restores this, then
            // applies the log after it.
            let Some(ref path) = self.snapshot_path else {
                return Ok(None);
            };
            let saved = kiseki_raft::snapshot_file::load_snapshot::<C>(path)?;
            return Ok(saved.map(|(meta, data)| openraft::storage::Snapshot {
                meta,
                snapshot: Cursor::new(data),
            }));
        };
        let snap = inner.image();
        let data = serde_json::to_vec(&snap).map_err(io::Error::other)?;
        let meta = SnapshotMetaOf::<C> {
            last_log_id: Some(*last),
            last_membership: inner.last_membership.clone(),
            snapshot_id: format!("snap-{}", last.index()),
        };
        Ok(Some(openraft::storage::Snapshot {
            meta,
            snapshot: Cursor::new(data),
        }))
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        self.clone()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use kiseki_common::ids::{NodeId, OrgId, ShardId};
    use uuid::Uuid;

    fn ns() -> String {
        "ns-test".to_owned()
    }

    fn org() -> OrgId {
        OrgId(Uuid::from_u128(0x4242))
    }

    fn shard(byte: u8) -> ShardId {
        ShardId(Uuid::from_u128(u128::from(byte) << 120))
    }

    fn full_range(s: ShardId) -> ShardRecord {
        ShardRecord {
            shard_id: s,
            range_start: [0u8; 32],
            range_end: [0xFFu8; 32],
            leader_node: NodeId(1),
            members: vec![],
        }
    }

    fn gold_tier_fidelity() -> NamespaceFidelity {
        NamespaceFidelity {
            tier_policy: vec![kiseki_composition::namespace::TierQuota {
                tier: "fast".to_owned(),
                quota_bytes: 1024,
            }],
            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools {
                inline: Some("fast".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// GH #192: snapshot-driven catch-up bypasses the per-command
    /// apply path, so `install_snapshot` must fire
    /// `ApplyHook::on_namespace_applied` for every namespace in the
    /// installed snapshot — otherwise a node that catches up via
    /// snapshot has a populated shard map but an empty gateway
    /// namespace registry. PR #232: the dispatched fidelity must be
    /// the snapshot record's creation-time fidelity, not defaults.
    /// D28e: holds are replicated state. Apply records and releases them
    /// idempotently, they survive a snapshot round trip, and the reclaim
    /// fence always reads the state machine's hold count: after apply and
    /// after a snapshot install that replaces the state.
    #[tokio::test]
    async fn retention_holds_are_replicated_state_and_drive_the_fence() {
        use super::super::commands::{RetentionHoldRecord, RetentionHoldScope};
        let rec = |ns: &str| RetentionHoldRecord {
            scope: RetentionHoldScope::Namespace(ns.to_owned()),
            at_ms: 7,
            ttl_seconds: 0,
            reason: "litigation".to_owned(),
        };
        let mut inner = StateMachineInner::new();
        inner.apply_command(&ControlCommand::SetRetentionHold {
            hold_id: "h1".into(),
            record: rec("a"),
        });
        // Idempotent: a retry, later by the clock, keeps the first record.
        let retry = inner.apply_command(&ControlCommand::SetRetentionHold {
            hold_id: "h1".into(),
            record: RetentionHoldRecord {
                at_ms: 8,
                ..rec("a")
            },
        });
        assert_eq!(retry, ControlResponse::Applied);
        // Another hold under the same id is refused, not reported as set.
        let other = inner.apply_command(&ControlCommand::SetRetentionHold {
            hold_id: "h1".into(),
            record: rec("b"),
        });
        assert_eq!(
            other,
            ControlResponse::HoldExists {
                hold_id: "h1".into()
            }
        );
        assert_eq!(inner.retention_holds.len(), 1);
        assert_eq!(inner.retention_holds["h1"], rec("a"));
        inner.apply_command(&ControlCommand::ReleaseRetentionHold {
            hold_id: "h1".into(),
        });
        inner.apply_command(&ControlCommand::ReleaseRetentionHold {
            hold_id: "h1".into(),
        });
        assert!(inner.retention_holds.is_empty());

        // Snapshot install replaces the state and tells the fence.
        let fence = Arc::new(kiseki_chunk::ReclaimFence::new());
        fence.set_caught_up(true);
        let mut sm = ControlStateMachine::new().with_reclaim_fence(Arc::clone(&fence));
        let mut holds = std::collections::BTreeMap::new();
        holds.insert("h2".to_owned(), rec("c"));
        let snap = ControlSnapshot {
            retention_holds: holds.clone(),
            ..ControlSnapshot::default()
        };
        let decoded: ControlSnapshot =
            serde_json::from_slice(&serde_json::to_vec(&snap).unwrap()).unwrap();
        assert_eq!(
            decoded.retention_holds, holds,
            "holds must survive a snapshot"
        );
        let meta = SnapshotMetaOf::<C> {
            last_log_id: None,
            last_membership: StoredMembershipOf::<C>::default(),
            snapshot_id: "snap-holds".to_owned(),
        };
        sm.install_snapshot(&meta, Cursor::new(serde_json::to_vec(&snap).unwrap()))
            .await
            .unwrap();
        assert_eq!(sm.retention_holds().await, holds);
        assert!(
            !fence.reclaim_allowed(kiseki_chunk::Cover::Holds),
            "an installed hold must close the fence"
        );

        // A snapshot from before holds existed decodes with none.
        let old = br#"{"namespaces":{}}"#;
        let empty: ControlSnapshot = serde_json::from_slice(old).unwrap();
        assert!(empty.retention_holds.is_empty());
        // One of a later version has something in it that would be lost.
        for later in [
            r#"{"namespaces":{},"more":1}"#,
            r#"{"namespaces":{},"rights":{"namespaces":{},"tenants":{},"more":1}}"#,
        ] {
            let read = serde_json::from_str::<ControlSnapshot>(later);
            assert!(read.is_err(), "{later}");
        }
        sm.install_snapshot(&meta, Cursor::new(old.to_vec()))
            .await
            .unwrap();
        assert!(
            fence.reclaim_allowed(kiseki_chunk::Cover::Holds),
            "a hold-free state must reopen the fence"
        );
    }

    /// I-T4: an approval is replicated state. It survives a snapshot, its
    /// window runs from the time the command carries, and a second answer
    /// is refused in the response.
    #[tokio::test]
    async fn an_access_approval_is_replicated_state() {
        use kiseki_control::iam::{AccessLevel, AccessRequest, AccessScope};
        let request = AccessRequest::new(
            "r1",
            "CN=alice",
            "t1",
            AccessScope::Tenant,
            "",
            AccessLevel::ReadOnly,
            1,
        );
        let at = request.requested_at_ms;
        let answer = |approve| ControlCommand::AnswerAccessRequest {
            request_id: "r1".into(),
            approve,
            at_ms: at,
        };
        let mut inner = StateMachineInner::new();
        assert!(matches!(
            inner.apply_command(&answer(true)),
            ControlResponse::AccessRejected { .. }
        ));
        inner.apply_command(&ControlCommand::RecordAccessRequest { request });
        assert_eq!(inner.apply_command(&answer(true)), ControlResponse::Applied);
        assert!(matches!(
            inner.apply_command(&answer(false)),
            ControlResponse::AccessRejected { .. }
        ));

        let snap = ControlSnapshot {
            access_requests: inner.access_requests,
            ..ControlSnapshot::default()
        };
        let meta = SnapshotMetaOf::<C> {
            last_log_id: None,
            last_membership: StoredMembershipOf::<C>::default(),
            snapshot_id: "snap-access".to_owned(),
        };
        let mut sm = ControlStateMachine::new();
        sm.install_snapshot(&meta, Cursor::new(serde_json::to_vec(&snap).unwrap()))
            .await
            .unwrap();
        assert_eq!(sm.snapshot().await.access_requests, snap.access_requests);
        let got = sm.access_request("r1").await.expect("kept");
        assert!(got.can_access_at("t1", at + 3_599_000));
        assert!(!got.can_access_at("t1", at + 3_600_000), "window closed");
        assert!(!got.can_access_at("t2", at));

        // A snapshot from before access requests existed decodes with none.
        sm.install_snapshot(&meta, Cursor::new(br#"{"namespaces":{}}"#.to_vec()))
            .await
            .unwrap();
        assert!(sm.access_request("r1").await.is_none());
    }

    /// A node that caught up by a snapshot has no log before it, so it has to
    /// find the snapshot again after a restart.
    #[tokio::test]
    async fn an_installed_snapshot_is_there_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let start = || ControlStateMachine::new().with_snapshot_path(dir.path().join("c.snapshot"));
        assert!(start().get_current_snapshot().await.unwrap().is_none());
        let mut from = ControlStateMachine::new();
        from.apply_for_tests(&ControlCommand::CreateNamespace {
            namespace_id: ns(),
            tenant_id: org(),
            shards: vec![full_range(shard(1))],
            fidelity: gold_tier_fidelity(),
        })
        .await;
        let sent = from.build_snapshot().await.unwrap();
        start()
            .install_snapshot(&sent.meta, sent.snapshot)
            .await
            .unwrap();

        let mut restarted = start();
        let kept = restarted.get_current_snapshot().await.unwrap();
        let kept = kept.expect("the installed snapshot");
        restarted
            .install_snapshot(&kept.meta, kept.snapshot)
            .await
            .unwrap();
        assert_eq!(restarted.snapshot().await, from.snapshot().await);
    }

    #[tokio::test]
    async fn installing_a_snapshot_does_what_its_commands_would_have() {
        /// What was called, in order, and whether the state was there.
        #[derive(Default)]
        struct Calls {
            state: std::sync::OnceLock<ControlStateMachine>,
            calls: std::sync::Mutex<Vec<String>>,
        }
        impl Calls {
            fn note(&self, call: String) {
                let inner = self.state.get().unwrap().inner.try_write().unwrap();
                assert!(inner.namespaces.contains_key(&ns()), "{call}: no state");
                self.calls.lock().unwrap().push(call);
            }
        }
        impl ApplyHook for Calls {
            fn on_shard_members(&self, id: ShardId, members: &[NodeId]) {
                self.note(format!("members {:x} {members:?}", id.0.as_u128()));
            }
            fn on_create_namespace(&self, _: &str, _: OrgId, id: ShardId, _: NodeId) {
                self.note(format!("create {:x}", id.0.as_u128()));
            }
            fn on_namespace_applied(&self, _: &str, t: OrgId, fidelity: &NamespaceFidelity) {
                assert_eq!((t, fidelity), (org(), &gold_tier_fidelity()));
                self.note("namespace".to_owned());
            }
            fn on_prepare_split(&self, parent: ShardId, new: ShardId) {
                let (parent, new) = (parent.0.as_u128(), new.0.as_u128());
                self.note(format!("{new:x} split from {parent:x}"));
            }
            fn on_draining_nodes(&self, draining: &std::collections::BTreeSet<NodeId>) {
                self.note(format!("draining {draining:?}"));
            }
        }

        let part = |id, members, split_from: Option<u128>| ShardSnapshot {
            shard_id: ShardId(uuid::Uuid::from_u128(id)),
            range_start: [0u8; 32],
            range_end: [0xFFu8; 32],
            leader_node: NodeId(1),
            members,
            split_from: split_from.map(|p| ShardId(uuid::Uuid::from_u128(p))),
        };
        let map = NamespaceShardMapSnapshot {
            namespace_id: ns(),
            tenant_id: org(),
            version: 1,
            shards: vec![
                part(0x10, vec![NodeId(1)], None),
                part(0x12, vec![NodeId(2)], Some(0x10)),
            ],
            fidelity: gold_tier_fidelity(),
        };
        let snap = ControlSnapshot {
            namespaces: HashMap::from([(ns(), map)]),
            draining_nodes: [NodeId(3)].into(),
            ..ControlSnapshot::default()
        };
        let meta = SnapshotMetaOf::<C> {
            last_log_id: None,
            last_membership: StoredMembershipOf::<C>::default(),
            snapshot_id: "snap-test".to_owned(),
        };
        let hook = std::sync::Arc::new(Calls::default());
        let mut sm = ControlStateMachine::with_apply_hook(hook.clone());
        assert!(hook.state.set(sm.clone()).is_ok());
        sm.install_snapshot(&meta, Cursor::new(serde_json::to_vec(&snap).unwrap()))
            .await
            .expect("install");
        assert_eq!(
            hook.calls.lock().unwrap().as_slice(),
            [
                "members 10 [NodeId(1)]",
                "create 10",
                "namespace",
                "members 12 [NodeId(2)]",
                "12 split from 10",
                "draining {NodeId(3)}",
            ]
        );
    }

    #[test]
    fn create_namespace_inserts_initial_shards_and_bumps_version_to_1() {
        let mut sm = StateMachineInner::new();
        let resp = sm.apply_command(&ControlCommand::CreateNamespace {
            namespace_id: ns(),
            tenant_id: org(),
            shards: vec![full_range(shard(1))],
            fidelity: gold_tier_fidelity(),
        });
        assert_eq!(resp, ControlResponse::NamespaceCreated { shard_count: 1 });
        let snap = sm.namespaces.get(&ns()).expect("ns inserted");
        assert_eq!(snap.version, 1);
        assert_eq!(snap.shards.len(), 1);
        assert_eq!(snap.shards[0].shard_id, shard(1));
        // PR #232: the command's fidelity is persisted in the state
        // machine record (restart replay / snapshot install restore
        // the creator's policy, not defaults).
        assert_eq!(snap.fidelity, gold_tier_fidelity());
    }

    #[test]
    fn create_namespace_is_idempotent_on_replay() {
        let mut sm = StateMachineInner::new();
        let cmd = ControlCommand::CreateNamespace {
            namespace_id: ns(),
            tenant_id: org(),
            shards: vec![full_range(shard(1))],
            fidelity: NamespaceFidelity::default(),
        };
        let _ = sm.apply_command(&cmd);
        let resp2 = sm.apply_command(&cmd);
        // Second apply must NOT bump version or duplicate shards —
        // openraft replays committed entries on snapshot install
        // followed by tail catch-up, and any non-idempotent apply
        // would diverge replicas.
        assert_eq!(
            resp2,
            ControlResponse::NamespaceExists { namespace_id: ns() }
        );
        assert!(
            !sm.apply_outcome(&cmd).1,
            "no Raft group for a loser's shard"
        );
        assert_eq!(sm.namespaces[&ns()].version, 1);
        assert_eq!(sm.namespaces[&ns()].shards.len(), 1);
    }

    /// I-L2: a shard was made on the disks that the members had then, not on
    /// those they have now, also for a node that learns of it by snapshot.
    #[tokio::test]
    async fn a_shard_keeps_the_disks_it_was_made_on() {
        type Disks = BTreeMap<u64, kiseki_raft::DiskId>;
        #[derive(Default)]
        struct Told(std::sync::Mutex<Vec<(ShardId, Disks)>>);
        impl ApplyHook for Told {
            fn on_shard_disks(&self, shard: ShardId, disks: &Disks) {
                self.0.lock().unwrap().push((shard, disks.clone()));
            }
            fn on_create_namespace(&self, _: &str, _: OrgId, _: ShardId, _: NodeId) {
                assert!(!self.0.lock().unwrap().is_empty(), "the disks come first");
            }
        }
        let [one, two, new] = [(); 3].map(|()| {
            let dir = tempfile::tempdir().unwrap();
            kiseki_raft::DiskId::of(dir.path()).unwrap()
        });
        let members = |disks: [kiseki_raft::DiskId; 2]| {
            let nodes = (1_u64..).zip(disks);
            let nodes = nodes
                .map(|(id, disk)| (id, kiseki_raft::KisekiNode::new("a:1").on_disk(Some(disk))));
            let nodes: BTreeMap<u64, kiseki_raft::KisekiNode> = nodes.collect();
            let voters = vec![nodes.keys().copied().collect()];
            EntryPayload::Membership(openraft::Membership::new(voters, nodes).unwrap())
        };
        let create = EntryPayload::Normal(ControlCommand::CreateNamespace {
            namespace_id: ns(),
            tenant_id: org(),
            shards: vec![full_range(shard(1))],
            fidelity: NamespaceFidelity::default(),
        });
        let payloads = [members([one, two]), create, members([one, new])];
        let entries = (1..).zip(payloads).map(|(index, payload)| {
            let log_id = openraft::testing::log_id::<C>(1, 1, index);
            Ok((openraft::entry::RaftEntry::new(log_id, payload), None))
        });
        let made = vec![(shard(1), Disks::from([(1, one), (2, two)]))];
        let told = Arc::new(Told::default());
        let mut sm = ControlStateMachine::with_apply_hook(told.clone());
        sm.apply(futures::stream::iter(entries)).await.unwrap();
        assert_eq!(*told.0.lock().unwrap(), made);

        let snap = sm.build_snapshot().await.unwrap();
        let told = Arc::new(Told::default());
        let mut other = ControlStateMachine::with_apply_hook(told.clone());
        let installed = other.install_snapshot(&snap.meta, snap.snapshot);
        installed.await.unwrap();
        assert_eq!(*told.0.lock().unwrap(), made);
    }

    #[test]
    fn snapshot_round_trips_through_install_path() {
        let mut sm = StateMachineInner::new();
        sm.apply_command(&ControlCommand::CreateNamespace {
            namespace_id: ns(),
            tenant_id: org(),
            shards: vec![full_range(shard(1))],
            fidelity: NamespaceFidelity::default(),
        });
        let snap = ControlSnapshot {
            namespaces: sm.namespaces.clone(),
            catalog: sm.catalog.clone(),
            draining_nodes: std::collections::BTreeSet::new(),
            evicted_nodes: std::collections::BTreeSet::new(),
            retention_holds: std::collections::BTreeMap::new(),
            access_requests: kiseki_control::iam::AccessRequests::default(),
            cluster_profile: None,
            staleness: StalenessRules::default(),
            prepared_splits: std::collections::BTreeMap::new(),
            given_up_shards: std::collections::BTreeSet::new(),
            prepared_merges: std::collections::BTreeMap::new(),
            merged_shards: std::collections::BTreeMap::new(),
            shard_disks: std::collections::BTreeMap::new(),
            access_keys: std::collections::BTreeMap::new(),
            rights: RightsRecords::default(),
            forced_removals: ForcedRemovals::default(),
            operation_records: Switches::default(),
            advisory: Policies::default(),
            key_counts: KeyCounts::default(),
            compressing: std::collections::BTreeSet::new(),
            quotas: QuotaRecords::default(),
            by_itself: ByItself::default(),
            closed_shards: std::collections::BTreeMap::new(),
            maintenance: InMaintenance::default(),
            merging: Merging::default(),
            shard_bounds: std::collections::BTreeMap::new(),
            cache: CachePolicies::default(),
            key_shares: KeyShares::new(),
            crypto_boundaries: std::collections::BTreeMap::new(),
            organizations: std::collections::BTreeMap::new(),
        };
        let bytes = serde_json::to_vec(&snap).expect("serialize");
        let parsed: ControlSnapshot = serde_json::from_slice(&bytes).expect("deserialize");
        assert_eq!(parsed.namespaces.len(), 1);
        assert_eq!(parsed.namespaces[&ns()].shards.len(), 1);
        assert_eq!(parsed.namespaces[&ns()].shards[0].shard_id, shard(1));
    }

    // ---- ADR-049 phase 1 catalog apply tests ----

    pub(in crate::cluster_control) fn inventory(
        node: u64,
        fast_gib: u64,
        slow_gib: u64,
    ) -> kiseki_common::NodeDeviceInventory {
        use kiseki_common::{DeviceEntry, MediaType, NodeDeviceInventory};
        use std::path::PathBuf;
        let gib = 1024 * 1024 * 1024;
        NodeDeviceInventory {
            node_id: NodeId(node),
            devices: vec![
                DeviceEntry {
                    mount_path: PathBuf::from(format!("/mnt/nvme{node}")),
                    media_class: MediaType::Nvme,
                    total_bytes: fast_gib * gib,
                    free_bytes: fast_gib * gib,
                    tag: None,
                    exclusive: true,
                },
                DeviceEntry {
                    mount_path: PathBuf::from(format!("/mnt/sata{node}")),
                    media_class: MediaType::Ssd,
                    total_bytes: slow_gib * gib,
                    free_bytes: slow_gib * gib,
                    tag: None,
                    exclusive: true,
                },
            ],
            refreshed_ms: 1_700_000_000_000,
        }
    }

    #[test]
    fn upsert_node_inventory_populates_catalog_and_bumps_inventory_clock() {
        let mut sm = StateMachineInner::new();
        let before_policy_ms = sm.catalog.policy_change_ms;
        let resp = sm.apply_command(&ControlCommand::UpsertNodeInventory {
            node_id: NodeId(7),
            inventory: inventory(7, 1500, 8000),
        });
        assert_eq!(resp, ControlResponse::Applied);
        assert_eq!(sm.catalog.inventories.len(), 1);
        assert!(sm.catalog.inventories.contains_key(&NodeId(7)));
        // policy_change_ms (the quiescence clock — N-5 fix) MUST NOT
        // be touched by inventory upserts; inventory_change_ms (D10)
        // MUST be bumped.
        assert_eq!(
            sm.catalog.policy_change_ms, before_policy_ms,
            "UpsertNodeInventory must not touch the quiescence clock"
        );
        assert!(sm.catalog.inventory_change_ms > 0);
    }

    #[test]
    fn upsert_node_inventory_is_idempotent_on_identical_inputs() {
        // I-DI6 (refresh idempotency): re-publishing identical
        // inventory MUST NOT touch inventory_change_ms either.
        let mut sm = StateMachineInner::new();
        sm.apply_command(&ControlCommand::UpsertNodeInventory {
            node_id: NodeId(7),
            inventory: inventory(7, 1500, 8000),
        });
        let after_first = sm.catalog.inventory_change_ms;
        // Sleep a millisecond so a clock-bump would be visible.
        std::thread::sleep(std::time::Duration::from_millis(2));
        sm.apply_command(&ControlCommand::UpsertNodeInventory {
            node_id: NodeId(7),
            inventory: inventory(7, 1500, 8000),
        });
        assert_eq!(
            sm.catalog.inventory_change_ms, after_first,
            "identical re-publish must be a no-op (I-DI6)"
        );
        assert_eq!(sm.catalog.inventories.len(), 1);
    }

    #[test]
    fn set_placement_policy_bumps_revision_and_quiescence_clock() {
        // The initial catalog policy is `PlacementPolicy::built_in_default()`
        // (auto-populated via `ClusterDeviceCatalog::default()`), so setting
        // built_in_default is a no-op (idempotent). To force a real change
        // we use a custom single-tier policy.
        use kiseki_common::{DeviceMatcher, MediaType, PolicyMode, TierCapacity, TierPolicy};
        let mut sm = StateMachineInner::new();
        let before_rev = sm.catalog.policy_revision;
        let custom_policy = kiseki_common::PlacementPolicy {
            tiers: vec![TierPolicy {
                tier: kiseki_common::FjallStoreTier::SmallObject,
                preferences: vec![DeviceMatcher::Class(MediaType::Ssd)],
                mode: PolicyMode::BestEffort,
                capacity: TierCapacity::Auto {
                    target_pct: 50,
                    floor_bytes: 1024 * 1024 * 1024,
                    ceiling_bytes: None,
                },
            }],
        };
        let resp = sm.apply_command(&ControlCommand::SetPlacementPolicy {
            policy: custom_policy,
            at_ms: 1,
        });
        assert_eq!(resp, ControlResponse::Applied);
        assert_eq!(sm.catalog.policy_revision, before_rev + 1);
        assert!(sm.catalog.policy_change_ms > 0);
    }

    #[test]
    fn set_workload_params_bumps_revision_and_quiescence_clock() {
        let mut sm = StateMachineInner::new();
        let before_rev = sm.catalog.policy_revision;
        let params = kiseki_common::WorkloadParams {
            avg_file_bytes: 64 * 1024,
            ..kiseki_common::WorkloadParams::default()
        };
        let resp = sm.apply_command(&ControlCommand::SetWorkloadParams { params, at_ms: 1 });
        assert_eq!(resp, ControlResponse::Applied);
        assert_eq!(sm.catalog.policy_revision, before_rev + 1);
        assert_eq!(sm.catalog.workload.avg_file_bytes, 64 * 1024);
        assert!(sm.catalog.policy_change_ms > 0);
    }

    /// ADR-035 phase 3 / I-N1: only a draining node is evicted, and an
    /// evicted node stays evicted and excluded, a cancel included (I-N7).
    #[test]
    fn eviction_is_terminal_and_only_follows_a_drain() {
        let mut sm = StateMachineInner::new();
        sm.apply_command(&ControlCommand::SetNodeEvicted { node_id: NodeId(3) });
        assert!(
            sm.evicted_nodes.is_empty(),
            "a node that is not draining is not evicted"
        );
        sm.apply_command(&ControlCommand::SetNodeDraining {
            node_id: NodeId(2),
            draining: true,
        });
        sm.apply_command(&ControlCommand::SetNodeEvicted { node_id: NodeId(2) });
        sm.apply_command(&ControlCommand::SetNodeDraining {
            node_id: NodeId(2),
            draining: false,
        });
        assert!(sm.evicted_nodes.contains(&NodeId(2)));
        assert!(
            sm.draining_nodes.contains(&NodeId(2)),
            "an evicted node stays excluded from placement"
        );
    }

    /// #373 item 3: two replicas applying the same entries at different
    /// times hold the same catalog. Before the fix apply read the wall
    /// clock, so the change clocks differed per replica.
    #[test]
    fn replicas_applying_the_same_entries_later_agree_373() {
        let cmds = [
            ControlCommand::UpsertNodeInventory {
                node_id: NodeId(7),
                inventory: inventory(7, 1500, 8000),
            },
            ControlCommand::SetWorkloadParams {
                params: kiseki_common::WorkloadParams {
                    avg_file_bytes: 64 * 1024,
                    ..kiseki_common::WorkloadParams::default()
                },
                at_ms: 1_700_000_000_123,
            },
        ];
        let mut a = StateMachineInner::new();
        for c in &cmds {
            a.apply_command(c);
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
        let mut b = StateMachineInner::new();
        for c in &cmds {
            b.apply_command(c);
        }
        assert_eq!(
            a.catalog, b.catalog,
            "replicas diverged on apply-time state"
        );
        assert_eq!(a.catalog.policy_change_ms, 1_700_000_000_123);
    }

    #[test]
    fn idempotent_policy_set_does_not_bump_revision() {
        // Replaying the same policy MUST NOT bump revision (I-DI6
        // applies broadly — idempotent applies don't churn the
        // catalog).
        let mut sm = StateMachineInner::new();
        sm.apply_command(&ControlCommand::SetPlacementPolicy {
            policy: kiseki_common::PlacementPolicy::built_in_default(),
            at_ms: 1,
        });
        let after_first = sm.catalog.policy_revision;
        sm.apply_command(&ControlCommand::SetPlacementPolicy {
            policy: kiseki_common::PlacementPolicy::built_in_default(),
            at_ms: 1,
        });
        assert_eq!(sm.catalog.policy_revision, after_first);
    }

    #[test]
    fn catalog_round_trips_through_full_snapshot_install_path() {
        // ADR-049 phase 1 wire test: snapshot includes catalog,
        // install repopulates it. Q36 acceptance: future field
        // additions are forward-compatible via #[serde(default)].
        //
        // Note: initial catalog policy is `built_in_default` (auto via
        // `ClusterDeviceCatalog::default()`), so setting `built_in_default`
        // would be a no-op. We use a tiny custom policy that *differs*
        // from the default so the revision bump is observable.
        use kiseki_common::{DeviceMatcher, MediaType, PolicyMode, TierCapacity, TierPolicy};
        let mut sm = StateMachineInner::new();
        sm.apply_command(&ControlCommand::CreateNamespace {
            namespace_id: ns(),
            tenant_id: org(),
            shards: vec![full_range(shard(1))],
            fidelity: NamespaceFidelity::default(),
        });
        sm.apply_command(&ControlCommand::UpsertNodeInventory {
            node_id: NodeId(7),
            inventory: inventory(7, 1500, 8000),
        });
        let custom_policy = kiseki_common::PlacementPolicy {
            tiers: vec![TierPolicy {
                tier: kiseki_common::FjallStoreTier::SmallObject,
                preferences: vec![DeviceMatcher::Class(MediaType::Ssd)],
                mode: PolicyMode::BestEffort,
                capacity: TierCapacity::Auto {
                    target_pct: 50,
                    floor_bytes: 1024 * 1024 * 1024,
                    ceiling_bytes: None,
                },
            }],
        };
        sm.apply_command(&ControlCommand::SetPlacementPolicy {
            policy: custom_policy,
            at_ms: 1,
        });
        let snap = ControlSnapshot {
            namespaces: sm.namespaces.clone(),
            catalog: sm.catalog.clone(),
            draining_nodes: std::collections::BTreeSet::new(),
            evicted_nodes: std::collections::BTreeSet::new(),
            retention_holds: std::collections::BTreeMap::new(),
            access_requests: kiseki_control::iam::AccessRequests::default(),
            cluster_profile: None,
            staleness: StalenessRules::default(),
            prepared_splits: std::collections::BTreeMap::new(),
            given_up_shards: std::collections::BTreeSet::new(),
            prepared_merges: std::collections::BTreeMap::new(),
            merged_shards: std::collections::BTreeMap::new(),
            shard_disks: std::collections::BTreeMap::new(),
            access_keys: std::collections::BTreeMap::new(),
            rights: RightsRecords::default(),
            forced_removals: ForcedRemovals::default(),
            operation_records: Switches::default(),
            advisory: Policies::default(),
            key_counts: KeyCounts::default(),
            compressing: std::collections::BTreeSet::new(),
            quotas: QuotaRecords::default(),
            by_itself: ByItself::default(),
            closed_shards: std::collections::BTreeMap::new(),
            maintenance: InMaintenance::default(),
            merging: Merging::default(),
            shard_bounds: std::collections::BTreeMap::new(),
            cache: CachePolicies::default(),
            key_shares: KeyShares::new(),
            crypto_boundaries: std::collections::BTreeMap::new(),
            organizations: std::collections::BTreeMap::new(),
        };
        let bytes = serde_json::to_vec(&snap).expect("serialize");
        let parsed: ControlSnapshot = serde_json::from_slice(&bytes).expect("deserialize");
        assert_eq!(parsed.namespaces.len(), 1);
        assert_eq!(parsed.catalog.inventories.len(), 1);
        assert!(parsed.catalog.inventories.contains_key(&NodeId(7)));
        assert_eq!(parsed.catalog.policy_revision, 1);
        assert_eq!(parsed.catalog.policy.tiers.len(), 1);
    }

    #[test]
    fn set_placement_policy_rejected_at_apply_when_absolute_overcommits() {
        // I-DI9 + DI-5 (unit-test seed): an operator pushing
        // `Absolute { 100 TiB }` SmallObject against a cluster with
        // F_total = 9 TiB must be rejected at apply time. The
        // catalog state stays unchanged so admin RPC + operator see
        // a clean "policy not adopted" surface.
        use kiseki_common::{DeviceMatcher, MediaType, PolicyMode, TierCapacity, TierPolicy};
        const TIB: u64 = 1024 * 1024 * 1024 * 1024;
        const GIB: u64 = 1024 * 1024 * 1024;
        let mut sm = StateMachineInner::new();
        // Seed inventories: 6 × 1.5 TiB NVMe.
        for n in 1u64..=6 {
            sm.apply_command(&ControlCommand::UpsertNodeInventory {
                node_id: NodeId(n),
                inventory: inventory(n, 1500, 0),
            });
        }
        let before_revision = sm.catalog.policy_revision;
        let policy = kiseki_common::PlacementPolicy {
            tiers: vec![TierPolicy {
                tier: kiseki_common::FjallStoreTier::SmallObject,
                preferences: vec![DeviceMatcher::Class(MediaType::Nvme)],
                mode: PolicyMode::BestEffort,
                capacity: TierCapacity::Absolute {
                    cluster_bytes: 100 * TIB,
                },
            }],
        };
        let resp = sm.apply_command(&ControlCommand::SetPlacementPolicy { policy, at_ms: 1 });
        match resp {
            ControlResponse::PolicyRejected { reason } => {
                // The reason should mention I-DI8 violation and the
                // demand/available values for operator clarity.
                assert!(
                    reason.contains("I-DI8") || reason.contains("exceeds available"),
                    "expected reject reason to mention I-DI8 / exceeds available, got: {reason}",
                );
            }
            other => panic!("expected PolicyRejected, got {other:?}"),
        }
        assert_eq!(
            sm.catalog.policy_revision, before_revision,
            "I-DI9: rejected SetPlacementPolicy must NOT bump policy_revision"
        );
        // Cluster still has F_total > 0 so the rejection is real.
        assert!(sm.catalog.f_total() > 0);
        let _ = GIB; // silence unused
    }

    #[test]
    fn pre_upgrade_snapshot_decodes_with_serde_default_catalog() {
        // Q36 acceptance: a pre-upgrade snapshot (no `catalog`
        // field in the JSON) MUST decode cleanly via
        // #[serde(default)] -> ClusterDeviceCatalog::default().
        //
        // After ADR-049 phase 5a continued, `ClusterDeviceCatalog::default()`
        // populates `policy` from `PlacementPolicy::built_in_default()` so
        // a fresh cluster has sensible defaults without an operator
        // `SetPlacementPolicy` apply. The pre-upgrade decode therefore
        // yields the full default policy, NOT an empty one.
        let pre_upgrade_json = r#"{"namespaces": {}}"#;
        let parsed: ControlSnapshot =
            serde_json::from_str(pre_upgrade_json).expect("forward-compat decode");
        assert!(parsed.namespaces.is_empty());
        assert!(parsed.catalog.inventories.is_empty());
        assert_eq!(parsed.catalog.policy_revision, 0);
        // Default policy covers every catalog-resolved tier.
        for tier in kiseki_common::FjallStoreTier::catalog_resolved() {
            assert!(
                parsed.catalog.policy.for_tier(tier).is_some(),
                "default policy must cover {tier:?}"
            );
        }
    }
}

/// D41 architect verdict: the `RecordSplit` rule, deterministic in apply.
#[cfg(test)]
mod split_rule_tests {
    use super::*;
    use crate::cluster_control::commands::ShardRecord;
    use kiseki_common::rights::{NamespaceRights, TenantRights};

    fn sid(n: u128) -> ShardId {
        ShardId(uuid::Uuid::from_u128(n))
    }

    fn mid(start: [u8; 32], end: [u8; 32]) -> [u8; 32] {
        kiseki_log::auto_split::compute_midpoint(&start, &end).expect("divisible")
    }

    /// The bootstrap namespace is in no map, and yet it is somebody's (I-A7): by its name as by its
    /// id.
    #[tokio::test]
    async fn the_bootstrap_namespace_belongs_to_the_bootstrap_tenant() {
        let state = ControlStateMachine::new();
        let id = bootstrap_namespace().0.to_string();
        for named in [BOOTSTRAP_NAMESPACE.0, id.as_str()] {
            let whose = state.namespace_tenant(named).await;
            assert_eq!(whose, Some(OrgId::BOOTSTRAP), "{named}");
        }
        assert_eq!(state.namespace_tenant("nobodys").await, None);
    }

    /// One namespace "ns" holding shard 10 over the full range.
    fn mapped() -> StateMachineInner {
        let mut sm = StateMachineInner::new();
        sm.apply_command(&ControlCommand::CreateNamespace {
            namespace_id: "ns".into(),
            tenant_id: OrgId(uuid::Uuid::nil()),
            shards: vec![ShardRecord {
                shard_id: sid(10),
                range_start: [0u8; 32],
                range_end: [0xFFu8; 32],
                leader_node: NodeId(1),
                members: vec![],
            }],
            fidelity: NamespaceFidelity::default(),
        });
        sm
    }

    fn split(ns: &str, source: u128, new: u128, midpoint: [u8; 32]) -> ControlCommand {
        ControlCommand::RecordSplit {
            namespace_id: ns.into(),
            source_shard_id: sid(source),
            new_shard_id: sid(new),
            midpoint,
            new_leader: NodeId(2),
            new_members: vec![NodeId(2), NodeId(3)],
        }
    }

    fn state(sm: &StateMachineInner) -> String {
        let mut ns: Vec<_> = sm.namespaces.values().cloned().collect();
        ns.sort_by(|a, b| a.namespace_id.cmp(&b.namespace_id));
        format!("{ns:?} {:?}", sm.prepared_splits)
    }

    /// Refused both as a split to record and as one to prepare.
    fn rejected(sm: &mut StateMachineInner, cmd: &ControlCommand) {
        for cmd in [cmd.clone(), preparing(cmd)] {
            let before = state(sm);
            let (r, dispatch) = sm.apply_outcome(&cmd);
            assert!(
                matches!(r, ControlResponse::SplitRejected { .. }),
                "{cmd}: expected a rejection, got {r}"
            );
            assert!(!dispatch, "{cmd}: a rejected split must fire no hook");
            assert_eq!(state(sm), before, "{cmd}: a rejected split changes nothing");
        }
    }

    /// The reservation of the split that `cmd` records.
    fn preparing(cmd: &ControlCommand) -> ControlCommand {
        let ControlCommand::RecordSplit {
            namespace_id,
            source_shard_id,
            new_shard_id,
            midpoint,
            new_leader,
            new_members,
        } = cmd.clone()
        else {
            panic!("{cmd} records no split")
        };
        ControlCommand::PrepareSplit {
            namespace_id,
            source_shard_id,
            new_shard_id,
            midpoint,
            new_leader,
            new_members,
        }
    }

    /// Prepare and record.
    fn recorded(sm: &mut StateMachineInner, cmd: &ControlCommand) -> (ControlResponse, bool) {
        let (r, dispatch) = sm.apply_outcome(&preparing(cmd));
        assert!(matches!(r, ControlResponse::SplitPrepared { .. }), "{r}");
        assert!(dispatch, "every node opens the new shard");
        sm.apply_outcome(cmd)
    }

    fn at_index(index: u64) -> LogIdOf<C> {
        use openraft::vote::RaftLeaderId;
        let leader = openraft::vote::leader_id_adv::CommittedLeaderId::new(1, 1);
        LogIdOf::<C>::new(leader.to_committed(), index)
    }

    /// I-L17: the number is the reservation's log index, and stays so when the
    /// command comes twice. Nothing else is promised the source meanwhile.
    #[test]
    fn a_prepared_split_holds_its_source_and_its_new_id() {
        let m = mid([0u8; 32], [0xFFu8; 32]);
        let mut sm = mapped();
        let cmd = split("ns", 10, 11, m);
        sm.last_applied_log = Some(at_index(7));
        let number = ControlResponse::SplitPrepared { number: 7 };
        assert_eq!(sm.apply_outcome(&preparing(&cmd)), (number.clone(), true));
        assert_eq!(sm.namespaces["ns"].version, 1, "the map waits");
        sm.last_applied_log = Some(at_index(9));
        assert_eq!(sm.apply_outcome(&preparing(&cmd)), (number, false));

        rejected(&mut sm, &split("ns", 10, 12, m)); // a second split of it
        let mut elsewhere = split("ns", 10, 11, m);
        if let ControlCommand::RecordSplit { new_members, .. } = &mut elsewhere {
            *new_members = vec![NodeId(2)];
        }
        rejected(&mut sm, &elsewhere);
        rejected(&mut sm, &split("", 1, 11, m)); // the id for another shard
        assert!(sm.apply_outcome(&cmd).1);
        assert!(sm.prepared_splits.is_empty(), "recorded, so over");
        let new = &sm.namespaces["ns"].shards[1];
        assert_eq!((new.shard_id, new.split_from), (sid(11), Some(sid(10))));
    }

    /// I-L17: the map changes only for a split that its shard's log was asked
    /// about.
    #[test]
    fn a_split_that_was_not_prepared_is_not_recorded() {
        let m = mid([0u8; 32], [0xFFu8; 32]);
        let mut sm = mapped();
        let before = state(&sm);
        let (r, dispatch) = sm.apply_outcome(&split("ns", 10, 11, m));
        assert!(matches!(r, ControlResponse::SplitRejected { .. }), "{r}");
        assert!(!dispatch);
        assert_eq!(state(&sm), before);
    }

    #[test]
    fn an_abandoned_split_frees_its_source() {
        let m = mid([0u8; 32], [0xFFu8; 32]);
        let mut sm = mapped();
        let cmd = split("ns", 10, 11, m);
        let abandon = |new| ControlCommand::AbandonSplit {
            source_shard_id: sid(10),
            new_shard_id: sid(new),
        };
        assert!(sm.apply_outcome(&preparing(&cmd)).1);
        assert!(!sm.apply_outcome(&abandon(12)).1, "another split's end");
        assert_eq!(sm.prepared_splits.len(), 1);
        assert!(sm.apply_outcome(&abandon(11)).1, "every node closes it");
        assert!(!sm.apply_outcome(&abandon(11)).1);
        let (r, _) = sm.apply_outcome(&cmd);
        assert!(matches!(r, ControlResponse::SplitRejected { .. }), "{r}");
        // Its id is not used again: whatever is said about it is about it.
        let (r, dispatch) = sm.apply_outcome(&preparing(&cmd));
        assert!(matches!(r, ControlResponse::SplitRejected { .. }), "{r}");
        assert!(!dispatch);
        assert!(recorded(&mut sm, &split("ns", 10, 12, m)).1);
        // Too late for one that is recorded.
        assert!(!sm.apply_outcome(&abandon(12)).1);
        assert_eq!(sm.namespaces["ns"].shards.len(), 2);
    }

    /// A new shard takes the id of no other Raft group, and no namespace takes
    /// that of a new shard. Its members are nodes that stay.
    #[test]
    fn a_new_shard_has_an_id_and_members_of_its_own() {
        let m = mid([0u8; 32], [0xFFu8; 32]);
        let mut sm = mapped();
        let refused = |sm: &mut StateMachineInner, cmd: &ControlCommand| {
            let before = state(sm);
            let (r, dispatch) = sm.apply_outcome(cmd);
            assert!(matches!(r, ControlResponse::SplitRejected { .. }), "{cmd}");
            assert!(!dispatch, "{cmd}");
            assert_eq!(state(sm), before, "{cmd}");
        };
        for group in [
            BOOTSTRAP_SHARD,
            super::super::types::CONTROL_RAFT_GROUP_ID,
            kiseki_audit::raft::openraft_store::AUDIT_RAFT_GROUP_ID,
        ] {
            refused(&mut sm, &preparing(&split("ns", 10, group.0.as_u128(), m)));
        }
        sm.evicted_nodes.insert(NodeId(3));
        refused(&mut sm, &preparing(&split("ns", 10, 11, m)));
        sm.evicted_nodes.clear();

        let abandon = ControlCommand::AbandonSplit {
            source_shard_id: sid(10),
            new_shard_id: sid(11),
        };
        assert!(sm.apply_outcome(&preparing(&split("ns", 10, 11, m))).1);
        for _ in 0..2 {
            assert!(!sm.is_new(sid(11)));
            let create = ControlCommand::CreateNamespace {
                namespace_id: "other".into(),
                tenant_id: OrgId(uuid::Uuid::nil()),
                shards: vec![super::super::commands::ShardRecord {
                    shard_id: sid(11),
                    range_start: [0u8; 32],
                    range_end: [0xFFu8; 32],
                    leader_node: NodeId(1),
                    members: vec![NodeId(1)],
                }],
                fidelity: super::super::commands::NamespaceFidelity::default(),
            };
            refused(&mut sm, &create);
            sm.apply_outcome(&abandon);
        }
    }

    /// A shard that a split made is opened as such, after the one it comes
    /// from, on a node that learns of it by snapshot only.
    #[tokio::test]
    async fn a_snapshot_opens_split_shards_after_their_parents() {
        #[derive(Default)]
        struct Opened(std::sync::Mutex<Vec<String>>);
        impl ApplyHook for Opened {
            fn on_create_namespace(&self, _: &str, _: OrgId, shard: ShardId, _: NodeId) {
                let call = format!("create {:x}", shard.0.as_u128());
                self.0.lock().unwrap().push(call);
            }
            fn on_prepare_split(&self, parent: ShardId, new: ShardId) {
                let (parent, new) = (parent.0.as_u128(), new.0.as_u128());
                self.0
                    .lock()
                    .unwrap()
                    .push(format!("{new:x} of {parent:x}"));
            }
            fn on_record_split(&self, new: ShardId) {
                let call = format!("wait for {:x}", new.0.as_u128());
                self.0.lock().unwrap().push(call);
            }
            fn on_abandon_split(&self, new: ShardId) {
                let call = format!("close {:x}", new.0.as_u128());
                self.0.lock().unwrap().push(call);
            }
        }

        let full = ([0u8; 32], [0xFFu8; 32]);
        let m = mid(full.0, full.1);
        let mut leader = ControlStateMachine::new();
        {
            let mut inner = leader.inner.write().await;
            *inner = mapped();
            // The ids go down, so that no order of ids gives the right one.
            assert!(recorded(&mut inner, &split("ns", 10, 9, m)).1);
            assert!(recorded(&mut inner, &split("ns", 9, 8, mid(m, full.1))).1);
            let last = split("ns", 8, 7, mid(mid(m, full.1), full.1));
            assert!(inner.apply_outcome(&preparing(&last)).1);
            inner.last_applied_log = Some(at_index(5));
        }
        let snap = leader.build_snapshot().await.unwrap();
        let hook = std::sync::Arc::new(Opened::default());
        let map = std::sync::Arc::new(NamespaceShardMapStore::new());
        let mut follower = ControlStateMachine::with_apply_hook(hook.clone());
        follower.shard_map = Some(std::sync::Arc::clone(&map));
        follower
            .install_snapshot(&snap.meta, snap.snapshot)
            .await
            .unwrap();
        let opened = hook.0.lock().unwrap().clone();
        let there = ["create a", "9 of a", "8 of 9", "7 of 8"];
        // The last one is only reserved.
        assert_eq!(opened, [&there[..], &["wait for 9", "wait for 8"]].concat());
        let there = map.get("ns", OrgId(uuid::Uuid::nil())).unwrap();
        let ids: Vec<_> = there.shards.iter().map(|s| s.shard_id).collect();
        assert_eq!(ids, [sid(10), sid(9), sid(8)], "7 is not in the map yet");
        assert_eq!(follower.prepared_splits().await.len(), 1);

        // A node that has opened the last one learns of its end the same way.
        {
            let mut inner = leader.inner.write().await;
            assert!(inner.abandon_split(sid(8), sid(7)));
            inner.last_applied_log = Some(at_index(6));
        }
        let snap = leader.build_snapshot().await.unwrap();
        hook.0.lock().unwrap().clear();
        follower
            .install_snapshot(&snap.meta, snap.snapshot)
            .await
            .unwrap();
        let calls = hook.0.lock().unwrap().clone();
        assert_eq!(
            calls,
            [
                "create a",
                "9 of a",
                "8 of 9",
                "wait for 9",
                "wait for 8",
                "close 7"
            ]
        );
        assert!(!follower.is_new_shard(sid(7)).await);
    }

    /// The gateway's map on a node follows the record, once.
    #[test]
    fn a_recorded_split_reaches_the_gateways_map() {
        let m = mid([0u8; 32], [0xFFu8; 32]);
        let map = NamespaceShardMapStore::new();
        let org = OrgId(uuid::Uuid::nil());
        let whole = mapped().namespaces["ns"].to_topology();
        map.install(whole.clone());
        let cmd = split("ns", 10, 11, m);
        for _ in 0..2 {
            ControlStateMachine::hydrate_shard_map(&map, &cmd);
            let there = map.get("ns", org).unwrap();
            assert_eq!(there.version, 2);
            let route = |key| kiseki_control::shard_topology::route_to_shard(&there, &key);
            assert_eq!(route([0u8; 32]), Some(sid(10)));
            assert_eq!(route(m), Some(sid(11)));
            assert_eq!(there.shards[1].members, [NodeId(2), NodeId(3)]);
        }
        map.install(whole);
        assert_eq!(map.get("ns", org).unwrap().version, 2, "an older map");
    }

    #[test]
    fn a_split_of_a_mapped_shard_at_its_midpoint_is_recorded() {
        let mut sm = mapped();
        let m = mid([0u8; 32], [0xFFu8; 32]);
        let (r, dispatch) = recorded(&mut sm, &split("ns", 10, 11, m));
        assert_eq!(
            r,
            ControlResponse::SplitRecorded {
                new_shard_id: sid(11)
            }
        );
        assert!(dispatch);
        let map = &sm.namespaces["ns"];
        assert_eq!(map.shards.len(), 2);
        assert_eq!(map.version, 2);
        assert_eq!(map.shards[0].range_end, m);
        assert_eq!(map.shards[1].range_start, m);
    }

    /// F1: every shortcut that used to fall through to the hook.
    #[test]
    fn a_rejected_split_changes_nothing_and_fires_no_hook() {
        let m = mid([0u8; 32], [0xFFu8; 32]);
        let mut sm = mapped();
        rejected(&mut sm, &split("ns", 99, 11, m)); // unknown source
        rejected(&mut sm, &split("ns", 10, 10, m)); // new id = the source
        rejected(&mut sm, &split("", 1, 10, m)); // new id = a mapped shard
        rejected(&mut sm, &split("ns", 10, 1, m)); // new id = the root
        rejected(&mut sm, &split("no-such-ns", 10, 11, m)); // wrong namespace
        rejected(&mut sm, &split("", 10, 11, m)); // mapped source named map-less
        let mut wrong = m;
        wrong[31] ^= 1;
        rejected(&mut sm, &split("ns", 10, 11, wrong)); // not the midpoint
        rejected(
            &mut sm,
            &ControlCommand::RecordSplit {
                namespace_id: "ns".into(),
                source_shard_id: sid(10),
                new_shard_id: sid(11),
                midpoint: m,
                new_leader: NodeId(2),
                new_members: vec![NodeId(1), NodeId(3)],
            },
        ); // members omit the leader
    }

    /// F4: of two splits of one source, the second is refused everywhere.
    #[test]
    fn a_second_split_against_the_old_range_is_refused() {
        let m = mid([0u8; 32], [0xFFu8; 32]);
        let mut sm = mapped();
        assert!(recorded(&mut sm, &split("ns", 10, 11, m)).1);
        rejected(&mut sm, &split("ns", 10, 12, m));
    }

    /// F3: a retry after a half-failed split recomputes the old midpoint
    /// under a new id; it must not cut a degenerate shard.
    #[test]
    fn a_retry_after_a_half_failed_split_is_refused() {
        let m = mid([0u8; 32], [0xFFu8; 32]);
        let mut sm = mapped();
        assert!(recorded(&mut sm, &split("ns", 10, 11, m)).1);
        rejected(&mut sm, &split("ns", 10, 13, m));
    }

    #[test]
    fn an_exact_retry_of_a_committed_split_is_recorded_once() {
        let m = mid([0u8; 32], [0xFFu8; 32]);
        let mut sm = mapped();
        let cmd = split("ns", 10, 11, m);
        assert!(recorded(&mut sm, &cmd).1);
        let before = state(&sm);
        let (r, dispatch) = sm.apply_outcome(&cmd);
        assert_eq!(
            r,
            ControlResponse::SplitRecorded {
                new_shard_id: sid(11)
            }
        );
        assert!(!dispatch, "a duplicate fires no hook");
        assert_eq!(state(&sm), before);
    }

    /// What nothing routes to is not split: its upper half would be lost.
    #[test]
    fn the_bootstrap_shard_is_not_split() {
        let mut sm = mapped();
        let m = mid([0u8; 32], [0xFFu8; 32]);
        rejected(&mut sm, &split("", 1, 20, m));
        rejected(&mut sm, &split("ns", 1, 20, m));
    }

    /// A shard in two maps is ambiguous, whatever the insertion order.
    #[test]
    fn an_ambiguous_source_is_refused_in_any_order() {
        for order in [["a", "b"], ["b", "a"]] {
            let mut sm = StateMachineInner::new();
            for ns in order {
                sm.apply_command(&ControlCommand::CreateNamespace {
                    namespace_id: ns.into(),
                    tenant_id: OrgId(uuid::Uuid::nil()),
                    shards: vec![ShardRecord {
                        shard_id: sid(10),
                        range_start: [0u8; 32],
                        range_end: [0xFFu8; 32],
                        leader_node: NodeId(1),
                        members: vec![],
                    }],
                    fidelity: NamespaceFidelity::default(),
                });
            }
            assert_eq!(sm.owner_of(sid(10)), ShardOwner::Ambiguous);
            rejected(&mut sm, &split("a", 10, 11, mid([0u8; 32], [0xFFu8; 32])));
        }
    }

    /// HIPAA for organisation 7, and 3 s for the bootstrap namespace.
    fn staleness_commands() -> [ControlCommand; 2] {
        [
            ControlCommand::RecordTenantTags {
                tenant_id: OrgId(uuid::Uuid::from_u128(7)),
                tags: vec![kiseki_composition::namespace::ComplianceTag::Hipaa],
            },
            ControlCommand::SetReadStaleness {
                namespace_id: "default".into(),
                max_age_ms: Some(3000),
            },
        ]
    }

    /// ADR-010 §3: a tag of the tenant is on all its namespaces, and so is a
    /// hold. One of a namespace is on that one, by its name or its id.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // One case after the other, on one state.
    async fn a_tenants_namespaces_are_told_apart_by_tag_and_hold() {
        use super::super::commands::{RetentionHoldRecord, RetentionHoldScope as Scope};
        use kiseki_composition::namespace::ComplianceTag::{Custom, Gdpr, Hipaa, RevFadp};
        const NONE: ((bool, bool, bool), u64) = ((false, false, false), 1);
        let org = |n| OrgId(uuid::Uuid::from_u128(n));
        let made = |name: &str, of, compliance_tags| ControlCommand::CreateNamespace {
            namespace_id: name.to_owned(),
            tenant_id: org(of),
            shards: Vec::new(),
            fidelity: NamespaceFidelity {
                compliance_tags,
                ..NamespaceFidelity::default()
            },
        };
        let hold = |id: &str, scope| ControlCommand::SetRetentionHold {
            hold_id: id.into(),
            record: RetentionHoldRecord {
                scope,
                at_ms: 1,
                ttl_seconds: 1,
                reason: String::new(),
            },
        };
        let sm = &ControlStateMachine::new();
        let apply = |commands: Vec<ControlCommand>| async move {
            let mut inner = sm.inner.write().await;
            for cmd in &commands {
                inner.apply_outcome(cmd);
            }
        };
        let told = |of| async move {
            let all = sm.retention_of(org(of)).await.into_iter();
            all.map(|n| ((n.retention_implied, n.hold_active, n.held_by_tag), n.count))
                .collect::<Vec<_>>()
        };
        apply(vec![
            made("plain", 7, vec![Custom("x".into())]),
            made("health", 7, vec![Hipaa]),
            made("people", 7, vec![Gdpr]),
            made("swiss", 7, vec![RevFadp]),
            made("theirs", 8, vec![Hipaa]),
        ])
        .await;
        assert_eq!(
            told(7).await,
            [NONE, ((true, false, false), 2), ((true, true, true), 1)]
        );
        // By the tag alone. A hint that such an object may go early is refused (ADR-021 §16).
        let id = NamespaceId(namespace_uuid("tagged"));
        let (plain, tagged) = (uuid::Uuid::from_u128(70), id.0.to_string());
        assert!(!sm.is_held(org(6), id).await);
        apply(vec![
            made(&tagged, 6, vec![Hipaa]),
            made(&plain.to_string(), 6, vec![Gdpr]),
        ])
        .await;
        assert!(sm.is_held(org(6), id).await);
        assert!(!sm.is_held(org(6), NamespaceId(plain)).await);
        // An old entry, under its bucket.
        let health = NamespaceId(namespace_uuid("health"));
        assert!(sm.is_held(org(7), health).await);
        let owner = sm.namespace_tenant(&health.0.to_string()).await;
        assert_eq!(owner, Some(org(7)));
        let people = NamespaceId(namespace_uuid("people"));
        assert!(!sm.is_held(org(7), people).await);
        let tags = vec![Hipaa];
        let tenant_id = org(6);
        apply(vec![ControlCommand::RecordTenantTags { tenant_id, tags }]).await;
        assert!(sm.is_held(org(6), NamespaceId(plain)).await);
        assert_eq!(told(9).await, []);
        assert_eq!(told(1).await, [NONE], "the bootstrap namespace");
        let by_id = namespace_uuid("people").to_string();
        apply(vec![
            hold("a", Scope::Namespace("health".into())),
            hold("b", Scope::Namespace(by_id)),
            hold("c", Scope::Namespace("theirs".into())),
        ])
        .await;
        let some = [NONE, ((true, false, false), 1), ((true, true, false), 2)];
        assert_eq!(told(7).await, some);
        apply(vec![hold("d", Scope::Org(org(7)))]).await;
        assert_eq!(
            told(7).await,
            [((false, true, false), 1), ((true, true, false), 3)]
        );
        apply(vec![
            ControlCommand::ReleaseRetentionHold {
                hold_id: "d".into(),
            },
            ControlCommand::RecordTenantTags {
                tenant_id: org(7),
                tags: vec![Gdpr],
            },
        ])
        .await;
        // HIPAA's hold does not answer for the tenant's new tag.
        let both = [((true, false, false), 2), ((true, true, false), 2)];
        assert_eq!(told(7).await, both);
        assert_eq!(told(8).await, [((true, true, false), 1)]);
        // The tenant's tag makes one for each of its namespaces.
        apply(vec![ControlCommand::RecordTenantTags {
            tenant_id: org(1),
            tags: vec![Hipaa],
        }])
        .await;
        assert_eq!(told(1).await, [((true, true, true), 1)]);
    }

    /// Every read of an object asks these. Behind each other, they halved what a node
    /// serves.
    #[tokio::test]
    async fn reads_do_not_wait_for_each_other() {
        let sm = ControlStateMachine::new();
        let (ns, tenant) = (bootstrap_namespace(), OrgId(uuid::Uuid::from_u128(7)));
        let _reading = sm.inner.read().await;
        let ask = async {
            sm.staleness_terms(ns, tenant).await;
            sm.namespace_rights(ns).await;
            sm.tenant_rights(tenant).await;
        };
        let asked = tokio::time::timeout(std::time::Duration::from_secs(5), ask).await;
        assert!(asked.is_ok(), "a reader waits for another one");
    }

    /// I-K9: a namespace is bound by its own tags and by its organisation's.
    /// Nothing takes a tag away; a preference can return to the default.
    #[tokio::test]
    async fn staleness_terms_are_the_namespaces_and_its_organisations() {
        use kiseki_composition::namespace::ComplianceTag::{Gdpr, Hipaa};
        let sm = &ControlStateMachine::new();
        let ns = |n| NamespaceId(uuid::Uuid::from_u128(n));
        let org = |n| OrgId(uuid::Uuid::from_u128(n));
        let mut commands = vec![
            ControlCommand::RecordTenantTags {
                tenant_id: org(7),
                tags: vec![Gdpr],
            },
            ControlCommand::SetReadStaleness {
                namespace_id: ns(1).0.to_string(),
                max_age_ms: Some(2500),
            },
        ];
        for (n, compliance_tags) in [(1, vec![Hipaa]), (2, vec![])] {
            commands.push(ControlCommand::CreateNamespace {
                namespace_id: ns(n).0.to_string(),
                tenant_id: org(7),
                shards: Vec::new(),
                fidelity: NamespaceFidelity {
                    compliance_tags,
                    ..NamespaceFidelity::default()
                },
            });
        }
        let apply = |commands: Vec<ControlCommand>| async move {
            let mut inner = sm.inner.write().await;
            for cmd in &commands {
                inner.apply_outcome(cmd);
            }
        };
        let terms = |n, o| async move {
            let t = sm.staleness_terms(ns(n), org(o)).await;
            (t.preference_ms, t.has_hipaa)
        };
        apply(commands).await;
        assert_eq!(terms(1, 7).await, (Some(2500), true), "its own tag");
        assert_eq!(terms(2, 7).await, (None, false), "GDPR sets no bound");

        apply(vec![
            ControlCommand::RecordTenantTags {
                tenant_id: org(7),
                tags: vec![Hipaa],
            },
            ControlCommand::RecordTenantTags {
                tenant_id: org(7),
                tags: vec![],
            },
            ControlCommand::SetReadStaleness {
                namespace_id: ns(1).0.to_string(),
                max_age_ms: None,
            },
        ])
        .await;
        assert_eq!(terms(1, 7).await, (None, true));
        assert_eq!(terms(2, 7).await, (None, true), "its organisation's");
        assert_eq!(terms(2, 8).await, (None, false), "another's do not bind");
        assert_eq!(terms(3, 8).await, (None, true), "not heard of yet");
    }

    /// Review M1–M3: the registry rides every snapshot path. A follower that
    /// catches up by snapshot must accept the child split the leader
    /// accepts, or the replicas diverge.
    #[tokio::test]
    async fn a_snapshot_carries_a_prepared_split_to_a_follower() {
        let cmd = split("ns", 10, 11, mid([0u8; 32], [0xFFu8; 32]));
        let mut leader = ControlStateMachine::new();
        {
            let mut inner = leader.inner.write().await;
            *inner = mapped();
            assert!(inner.apply_outcome(&preparing(&cmd)).1);
            let request = kiseki_control::iam::AccessRequest::new(
                "r1",
                "CN=alice",
                "t1",
                kiseki_control::iam::AccessScope::Tenant,
                "",
                kiseki_control::iam::AccessLevel::ReadOnly,
                1,
            );
            inner.access_requests.record(request).unwrap();
            for cmd in staleness_commands() {
                inner.apply_outcome(&cmd);
            }
            inner.apply_outcome(&access_key(1, "KS1"));
            for cmd in [
                set_list(1, None, 5),
                set_settings(1, None, 6),
                make_namespace(60, 7, false, 7),
            ] {
                let set = inner.apply_outcome(&cmd).0;
                assert!(!matches!(set, ControlResponse::AccessRejected { .. }));
            }
            inner.last_applied_log = Some({
                use openraft::vote::RaftLeaderId;
                LogIdOf::<C>::new(
                    openraft::vote::leader_id_adv::CommittedLeaderId::new(1, 1).to_committed(),
                    3,
                )
            });
        }
        let built = leader.build_snapshot().await.unwrap();
        let current = leader
            .get_current_snapshot()
            .await
            .unwrap()
            .expect("applied");
        for snap in [built, current] {
            let mut follower = ControlStateMachine::new();
            follower
                .install_snapshot(&snap.meta, snap.snapshot)
                .await
                .unwrap();
            let terms = follower
                .staleness_terms(bootstrap_namespace(), OrgId(uuid::Uuid::from_u128(7)))
                .await;
            assert_eq!((terms.preference_ms, terms.has_hipaa), (Some(3000), true));
            let keys = follower.access_keys_of(OrgId(uuid::Uuid::from_u128(1)));
            assert_eq!(keys.await.len(), 1, "ADR-058 D2");
            let by = |set: Option<SealedRecord>| set.map(|set| set.set_by().as_u128());
            let (_, list) = follower.namespace_rights(bootstrap_namespace()).await;
            let tenant = OrgId(uuid::Uuid::from_u128(1));
            let settings = follower.tenant_rights(tenant).await;
            assert_eq!((by(list), by(settings)), (Some(5), Some(6)), "ADR-059 D8");
            let made = NamespaceId(uuid::Uuid::from_u128(60));
            let maker = follower.namespace_made_by(made).await;
            assert_eq!(maker, Some(uuid::Uuid::from_u128(7)), "its name (D6)");
            let mut inner = follower.inner.write().await;
            assert!(inner.access_requests.get("r1").is_some(), "I-T4");
            assert!(
                inner.apply_outcome(&cmd).1,
                "the follower records the split that the leader prepared"
            );
        }
    }

    fn access_key(tenant: u128, id: &str) -> ControlCommand {
        ControlCommand::RecordAccessKey {
            tenant_id: OrgId(uuid::Uuid::from_u128(tenant)),
            id: id.to_owned(),
            issued_ms: 5,
        }
    }

    fn set_list(tenant: u128, replaces: Option<u128>, change: u128) -> ControlCommand {
        let rights = NamespaceRights {
            list: Vec::new(),
            policy: None,
        };
        let (ns, change) = (bootstrap_namespace(), uuid::Uuid::from_u128(change));
        let rights = SealedRecord::of_namespace(
            ns,
            &rights,
            &kiseki_composition::rights::JudgedBy::default(),
            change,
            &rights_key(),
        );
        ControlCommand::SetNamespaceRights {
            tenant_id: OrgId(uuid::Uuid::from_u128(tenant)),
            namespace_id: ns,
            replaces: replaces.map(uuid::Uuid::from_u128),
            rights: rights.unwrap(),
        }
    }

    fn make_namespace(ns: u128, tenant: u128, list: bool, change: u128) -> ControlCommand {
        let (ns, change) = (
            NamespaceId(uuid::Uuid::from_u128(ns)),
            uuid::Uuid::from_u128(change),
        );
        let ControlCommand::SetNamespaceRights { rights, .. } =
            set_list(tenant, None, change.as_u128())
        else {
            unreachable!()
        };
        ControlCommand::MakeNamespace {
            namespace_id: ns.0.to_string(),
            tenant_id: OrgId(uuid::Uuid::from_u128(tenant)),
            shards: Vec::new(),
            fidelity: NamespaceFidelity::default(),
            rights: list.then_some(rights),
            name: Some(SealedRecord::of_name(ns, "trials", change, &rights_key()).unwrap()),
        }
    }

    /// `I-NG7`: what is in it would be of every tenant.
    #[tokio::test]
    async fn the_clusters_namespace_is_the_clusters_own() {
        let sm = ControlStateMachine::new();
        let (segments, cluster) = (u128::MAX, u128::MAX);
        for (ns, tenant) in [(segments, 7), (60, cluster)] {
            let told = sm
                .apply_for_tests(&make_namespace(ns, tenant, false, 1))
                .await;
            assert!(
                matches!(told, ControlResponse::SplitRejected { .. }),
                "{told}"
            );
        }
        let its_own = make_namespace(segments, cluster, false, 2);
        let told = sm.apply_for_tests(&its_own).await;
        assert!(
            matches!(told, ControlResponse::NamespaceCreated { .. }),
            "{told}"
        );
    }

    /// ADR-059 D6: the first list and the name come in with the namespace, and of
    /// two who make one the second changes nothing of it.
    #[tokio::test]
    async fn a_namespace_has_its_makers_list_and_name_from_the_start() {
        let sm = ControlStateMachine::new();
        let id = |n: u128| NamespaceId(uuid::Uuid::from_u128(n));
        let tenant = |n: u128| OrgId(uuid::Uuid::from_u128(n));
        sm.apply_for_tests(&make_namespace(60, 7, true, 1)).await;
        sm.apply_for_tests(&make_namespace(61, 7, false, 2)).await;
        for (by, change) in [(7, 3), (8, 4)] {
            sm.apply_for_tests(&make_namespace(60, by, true, change))
                .await;
        }
        let listed = |set: Option<SealedRecord>| set.map(|set| set.set_by().as_u128());
        assert_eq!(listed(sm.namespace_rights(id(60)).await.1), Some(1));
        assert_eq!(listed(sm.namespace_rights(id(61)).await.1), None);
        let made_by = |n| sm.namespace_made_by(id(n));
        assert_eq!(made_by(60).await, Some(uuid::Uuid::from_u128(1)));
        assert_eq!(made_by(61).await, Some(uuid::Uuid::from_u128(2)));
        assert_eq!(made_by(62).await, None);
        let names = sm.namespace_names(tenant(7)).await;
        let names: Vec<_> = names
            .iter()
            .map(|(id, name, rights)| {
                let name = name.open_name(*id, &rights_key()).unwrap();
                (*id, name, listed(rights.clone()))
            })
            .collect();
        let trials = |n, change| (id(n), "trials".to_owned(), change);
        assert_eq!(names, [trials(60, Some(1)), trials(61, None)]);
        assert_eq!(sm.namespace_names(tenant(8)).await, []);
    }

    /// @lemma I-Acc2. A list is kept under the namespace's id, so nobody makes "another"
    /// namespace under another spelling of it and gives that one a list.
    #[tokio::test]
    async fn a_new_namespace_has_one_spelling() {
        let sm = ControlStateMachine::new();
        let ns = uuid::Uuid::from_u128(0xab);
        sm.apply_for_tests(&make_namespace(0xab, 7, true, 1)).await;
        let bucket = namespace_uuid("trials");
        for spelling in [ns.to_string().to_uppercase(), "trials".to_owned()] {
            let mut again = make_namespace(0xab, 7, true, 2);
            if let ControlCommand::MakeNamespace { namespace_id, .. } = &mut again {
                *namespace_id = spelling;
            }
            let refused = sm.apply_for_tests(&again).await;
            assert!(
                matches!(refused, ControlResponse::SplitRejected { .. }),
                "{refused:?}"
            );
        }
        let made_by = |id| sm.namespace_made_by(NamespaceId(id));
        assert_eq!(made_by(ns).await, Some(uuid::Uuid::from_u128(1)));
        assert_eq!(made_by(bucket).await, None);
    }

    /// @lemma I-Acc3. A node that has not heard yet that the tenant has settings makes
    /// no namespace without the list that they give: its maker would have no right in it.
    #[tokio::test]
    async fn with_settings_no_namespace_is_without_a_list() {
        let sm = ControlStateMachine::new();
        let create = |n: u128| ControlCommand::CreateNamespace {
            namespace_id: uuid::Uuid::from_u128(n).to_string(),
            tenant_id: OrgId(uuid::Uuid::from_u128(7)),
            shards: Vec::new(),
            fidelity: NamespaceFidelity::default(),
        };
        let made = |r: &ControlResponse| matches!(r, ControlResponse::NamespaceCreated { .. });
        assert!(made(&sm.apply_for_tests(&create(70)).await));
        sm.apply_for_tests(&set_settings(7, None, 9)).await;
        for unlisted in [create(71), make_namespace(72, 7, false, 1)] {
            assert!(!made(&sm.apply_for_tests(&unlisted).await), "{unlisted}");
        }
        for fine in [
            make_namespace(72, 7, true, 1),
            make_namespace(73, 8, false, 1),
        ] {
            assert!(made(&sm.apply_for_tests(&fine).await), "{fine}");
        }
    }

    fn set_settings(tenant: u128, replaces: Option<u128>, change: u128) -> ControlCommand {
        let tenant_id = OrgId(uuid::Uuid::from_u128(tenant));
        let (none, change) = (TenantRights::default(), uuid::Uuid::from_u128(change));
        let rights = SealedRecord::of_tenant(tenant_id, &none, change, &rights_key());
        ControlCommand::SetTenantRights {
            tenant_id,
            replaces: replaces.map(uuid::Uuid::from_u128),
            rights: rights.unwrap(),
        }
    }

    fn rights_key() -> kiseki_gateway::tenant_key_cache::TenantKeyMaterial {
        let keks = std::collections::BTreeMap::from([(1, [1; 32])]);
        kiseki_gateway::tenant_key_cache::TenantKeyMaterial::new(keks, [2; 32]).unwrap()
    }

    /// ADR-059 D8: of two admins who change rights at the same time one is told
    /// so, and nobody changes another tenant's.
    #[test]
    fn a_change_of_rights_names_the_one_that_it_replaces() {
        let mut sm = StateMachineInner::new();
        for set in [set_list, set_settings] {
            for (replaces, change, takes) in [
                (Some(9), 1, false),
                (None, 1, true),
                // The same change, sent again.
                (None, 1, true),
                (None, 2, false),
                (Some(1), 2, true),
                (Some(1), 3, false),
                (None, 3, false),
            ] {
                let before = sm.rights.clone();
                let answer = sm.apply_outcome(&set(1, replaces, change)).0;
                let took = answer == ControlResponse::Applied;
                assert_eq!(took, takes, "{change} for {replaces:?}: {answer}");
                assert!(took || sm.rights == before);
            }
        }
        let has = sm.rights.clone();
        let refused = sm.apply_outcome(&set_list(2, Some(2), 4)).0;
        assert!(matches!(refused, ControlResponse::AccessRejected { .. }));
        let mut unknown = set_list(1, None, 5);
        if let ControlCommand::SetNamespaceRights { namespace_id, .. } = &mut unknown {
            *namespace_id = NamespaceId(uuid::Uuid::from_u128(77));
        }
        assert_eq!(sm.apply_outcome(&unknown).0, refused);
        assert_eq!(sm.rights, has);
        // Another tenant's settings are its own.
        let own = sm.apply_outcome(&set_settings(2, None, 1)).0;
        assert_eq!(own, ControlResponse::Applied);
        assert_eq!(sm.rights.tenants.len(), 2);
    }

    /// ADR-058 D2: a key is its tenant's, and a tenant has at most 100.
    #[test]
    fn an_access_key_is_its_tenants() {
        let mut sm = StateMachineInner::new();
        let refused = |sm: &mut StateMachineInner, cmd: &ControlCommand| {
            let before = sm.access_keys.len();
            let answer = sm.apply_outcome(cmd).0;
            assert_eq!(sm.access_keys.len(), before);
            match answer {
                ControlResponse::AccessRejected { reason } => reason,
                other => panic!("{other}"),
            }
        };
        let revoke = |tenant, id: &str| ControlCommand::RevokeAccessKey {
            tenant_id: OrgId(uuid::Uuid::from_u128(tenant)),
            id: id.to_owned(),
        };
        for n in 0..100 {
            let made = sm.apply_outcome(&access_key(1, &format!("KS{n}"))).0;
            assert!(matches!(made, ControlResponse::Applied), "{made}");
        }
        refused(&mut sm, &access_key(1, "KS100"));
        // Another tenant has its own hundred, but not the ids of the first.
        refused(&mut sm, &access_key(2, "KS7"));
        assert!(matches!(
            sm.apply_outcome(&access_key(2, "KS100")).0,
            ControlResponse::Applied
        ));
        // It can't tell a foreign key from one that is not there.
        let foreign = refused(&mut sm, &revoke(2, "KS7"));
        assert_eq!(foreign, refused(&mut sm, &revoke(2, "KS555")));
        let revoked = sm.apply_outcome(&revoke(1, "KS7")).0;
        assert!(matches!(revoked, ControlResponse::Applied), "{revoked}");
        refused(&mut sm, &revoke(1, "KS7"));
        let again = sm.apply_outcome(&access_key(1, "KS101")).0;
        assert!(matches!(again, ControlResponse::Applied), "{again}");
    }

    /// Review M4: an exact retry matches start, leader and members; any
    /// other collision with an existing id is refused.
    #[test]
    fn a_retry_with_other_leader_or_members_is_refused() {
        let m = mid([0u8; 32], [0xFFu8; 32]);
        let mut sm = mapped();
        assert!(recorded(&mut sm, &split("ns", 10, 11, m)).1);
        let mut other_leader = split("ns", 10, 11, m);
        let mut other_members = split("ns", 10, 11, m);
        if let ControlCommand::RecordSplit { new_leader, .. } = &mut other_leader {
            *new_leader = NodeId(3); // the members stay [2, 3]
        }
        if let ControlCommand::RecordSplit { new_members, .. } = &mut other_members {
            *new_members = vec![NodeId(2)];
        }
        rejected(&mut sm, &other_leader);
        rejected(&mut sm, &other_members);
    }

    /// Review M5: the map stays ordered by range when a shard that is not
    /// the last one splits.
    #[test]
    fn a_shard_is_split_in_the_middle_of_its_range_in_the_map() {
        let m = mid([0u8; 32], [0xFFu8; 32]);
        let mut sm = mapped();
        assert!(recorded(&mut sm, &split("ns", 10, 11, m)).1);
        let half = |shard| sm.shard_record(sid(shard)).unwrap().midpoint();
        assert_eq!(half(10), Some(mid([0u8; 32], m)));
        assert_eq!(half(11), Some(mid(m, [0xFFu8; 32])));
    }

    #[test]
    fn a_split_keeps_a_multi_shard_map_in_range_order() {
        let m = mid([0u8; 32], [0xFFu8; 32]);
        let mut sm = mapped();
        assert!(recorded(&mut sm, &split("ns", 10, 11, m)).1); // [10: 0..m] [11: m..FF]
        let q = mid([0u8; 32], m);
        assert!(recorded(&mut sm, &split("ns", 10, 12, q)).1);
        let starts: Vec<_> = sm.namespaces["ns"]
            .shards
            .iter()
            .map(|s| s.shard_id)
            .collect();
        assert_eq!(starts, vec![sid(10), sid(12), sid(11)]);
    }
}
