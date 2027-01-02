//! `ControlCommand` — the entries that flow through the control-plane
//! Raft log (ADR-033 §4).
//!
//! Every mutation to the cluster's namespace shard map is a
//! `ControlCommand` submitted via `client_write` on the leader of the
//! control-plane Raft group, then deterministically applied on every
//! node. The same command sequence produces the same `HashMap` state
//! on every replica — that is what makes consensus safe to drive
//! per-shard Raft group creation locally on each node.

use kiseki_common::ids::{NamespaceId, NodeId, OrgId, ShardId};
use kiseki_common::{NodeDeviceInventory, PlacementPolicy, WorkloadParams};
use kiseki_composition::rights::SealedRecord;
use serde::{Deserialize, Serialize};

use super::key_counts::{Counted, AHEAD_MS};

/// One mutation to the cluster's namespace shard map.
///
/// All variants are idempotent on replay so the state machine can
/// safely apply the same command twice (e.g. on snapshot install
/// followed by tail replay) without diverging from the leader.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ControlCommand {
    /// Create a brand-new namespace with the supplied initial shards.
    /// Idempotent: ignored if the namespace already exists.
    CreateNamespace {
        /// Stable namespace identifier (e.g. bucket name or
        /// `Uuid::from_u128(1)` for the bootstrap namespace).
        namespace_id: String,
        /// Owning tenant.
        tenant_id: OrgId,
        /// One per initial shard. Pre-computed by the caller (e.g.
        /// from `compute_shard_ranges`) so the state machine itself
        /// stays free of placement policy.
        shards: Vec<ShardRecord>,
        /// Full gateway-side namespace fidelity (PR #232 review
        /// blocker). Carried in the command so that EVERY path that
        /// registers the namespace with a gateway — live apply hook,
        /// restart log replay, snapshot install, and the boot drain
        /// pass — restores the exact tier policy / size-band pools /
        /// flags the creator requested, not defaults. Without this,
        /// the apply-hook registrar racing the admin handler could
        /// silently discard the request-supplied policy.
        fidelity: NamespaceFidelity,
    },
    /// Record that a shard has been split. Removes `source_shard_id`
    /// from the namespace's shards, replaces it with two halves —
    /// `[range_start, midpoint)` keeps `source_shard_id`, and
    /// `[midpoint, range_end)` becomes `new_shard_id`. The apply hook
    /// fires on every node so the new per-shard Raft group is
    /// created locally on every replica (ADR-033 §3).
    RecordSplit {
        /// Namespace whose shard map is being mutated.
        namespace_id: String,
        /// The shard being split. Must exist in the namespace map
        /// or the command is a no-op (idempotent on replay).
        source_shard_id: ShardId,
        /// The new shard's id — caller-allocated so leader and
        /// followers all converge on the same id (every replica's
        /// apply hook needs the exact same id when it locally
        /// creates the per-shard Raft group).
        new_shard_id: ShardId,
        /// 256-bit key-range midpoint where the source's range is
        /// split. The new shard owns `[midpoint, source.range_end)`;
        /// the source keeps `[source.range_start, midpoint)`.
        midpoint: [u8; 32],
        /// Best-effort leader placement for the new shard
        /// (round-robin across nodes per ADR-033 §3).
        new_leader: NodeId,
        /// The new shard's Raft voters (D28g). Empty means every node.
        #[serde(default)]
        new_members: Vec<NodeId>,
    },
    /// I-L14: end a prepared merge. `lower`'s log has given its range away and
    /// `upper`'s log has taken it, so `upper` has both ranges and `lower`
    /// leaves the map (ADR-034 §2a).
    RecordMerge {
        /// The merge's number ([`Self::PrepareMerge`]).
        number: u64,
        /// The shard that gave all it had.
        lower_shard_id: ShardId,
        /// The shard that has it now.
        upper_shard_id: ShardId,
    },
    /// I-L14: reserve a merge of two shards, before the lower one's log
    /// begins it. Every check that `RecordMerge` would fail on is made now.
    /// The answer has the merge's number.
    PrepareMerge {
        /// The shard that gives all it has.
        lower_shard_id: ShardId,
        /// The one right above it.
        upper_shard_id: ShardId,
    },
    /// ADR-049 — upsert this node's device inventory into the
    /// cluster catalog. Submitted at boot AND every
    /// `KISEKI_INVENTORY_REFRESH_MS` (default 60 s). Apply MUST be
    /// idempotent on identical inputs (I-DI6): re-publishing an
    /// unchanged inventory MUST NOT bump `policy_revision` and
    /// MUST NOT touch `policy_change_ms`. It MAY update
    /// `inventory_change_ms` for D10 observability.
    UpsertNodeInventory {
        /// The node this inventory belongs to.
        node_id: NodeId,
        /// Discovered + tagged devices.
        inventory: NodeDeviceInventory,
    },
    /// ADR-049 — replace the cluster placement policy. Apply
    /// runs the I-DI9 gate (re-resolve against current inventories;
    /// Strict rejects if any node would violate I-DI8). On commit,
    /// bumps `policy_revision` and `policy_change_ms` (the
    /// `await_catalog_ready` quiescence clock; rev-4 N-5 fix).
    SetPlacementPolicy {
        /// The new policy to install.
        policy: PlacementPolicy,
        /// #373 item 3: the proposer's wall clock (epoch ms). Apply sets
        /// `policy_change_ms` from it, never from its own clock, so
        /// replicas agree. 0 in entries written before the field.
        #[serde(default)]
        at_ms: u64,
    },
    /// ADR-049 — replace the cluster workload parameters
    /// (capacity-formula inputs). Apply runs the I-DI9 gate.
    /// On commit, bumps `policy_revision` and `policy_change_ms`
    /// (same quiescence clock as `SetPlacementPolicy`).
    SetWorkloadParams {
        /// The new workload params to install.
        params: WorkloadParams,
        /// #373 item 3: the proposer's wall clock, as for
        /// `SetPlacementPolicy`.
        #[serde(default)]
        at_ms: u64,
    },
    /// ADR-035 phase 3: a draining node that holds no slot in any shard
    /// becomes Evicted. Terminal (I-N1). Proposed by the control-plane
    /// leader; a node that is not draining is left unchanged.
    SetNodeEvicted {
        /// The drained node, which now holds no slot in any shard.
        node_id: NodeId,
    },
    /// ADR-035 §2 / #342: mark a node draining (`DrainNode`) or not
    /// (`CancelDrain`, I-N7). Every shard leader then moves its voter slot
    /// to a caught-up learner and removes it (I-N3). Idempotent; an
    /// evicted node is not changed.
    SetNodeDraining {
        /// The node being drained.
        node_id: NodeId,
        /// `true` to drain, `false` to cancel.
        draining: bool,
    },
    /// ADR-051 rev 2 / D28e: place a retention hold. While any hold is
    /// in the replicated state, no node reclaims chunk data (Alternative
    /// C). Idempotent: a hold id already present keeps its first record.
    SetRetentionHold {
        /// Caller-chosen hold id.
        hold_id: String,
        /// The record kept for the hold.
        record: RetentionHoldRecord,
    },
    /// Release a retention hold. Idempotent.
    ReleaseRetentionHold {
        /// The hold to release.
        hold_id: String,
    },
    /// The cluster's deployment profile (owner decision, 2026-12-19: the
    /// profile is per cluster). Applied only while none is recorded: the
    /// first record stands for the cluster's lifetime.
    SetClusterProfile {
        /// `production`, `test` or `dev`.
        profile: String,
    },
    /// I-T4: a cluster admin asks for access to a tenant's data. Stored
    /// unanswered whatever it carries; an id already present is unchanged.
    /// Requests that are spent as of this one's time are dropped.
    RecordAccessRequest {
        /// The request, stamped by the control-plane leader.
        request: kiseki_control::iam::AccessRequest,
    },
    /// I-T4: the tenant's answer. The first answer stands.
    AnswerAccessRequest {
        /// The request.
        request_id: String,
        /// Whether it is granted.
        approve: bool,
        /// The control-plane leader's wall clock; the window runs from it.
        at_ms: u64,
    },
    /// I-K9: the compliance tags an organisation was created with. They bind
    /// every namespace of the tenant. Tags are added, never taken away.
    RecordTenantTags {
        /// The organisation.
        tenant_id: OrgId,
        /// Its tags.
        tags: Vec<kiseki_composition::namespace::ComplianceTag>,
    },
    /// I-CS2: how old an object read of a namespace may be, before what its
    /// compliance tags allow (I-K9). `None` returns it to the default.
    SetReadStaleness {
        /// The namespace.
        namespace_id: String,
        /// The preference, in milliseconds.
        max_age_ms: Option<u64>,
    },
    /// Reserve a split (ADR-033 §3a, step 1): every check that `RecordSplit`
    /// would fail on is made now, and nothing may break them until the split
    /// is recorded or given up. The answer has the split's number.
    PrepareSplit {
        /// Whose map has the source.
        namespace_id: String,
        /// The shard that is split.
        source_shard_id: ShardId,
        /// The id of the new one.
        new_shard_id: ShardId,
        /// The first key of the new one.
        midpoint: [u8; 32],
        /// Where the new one is led from.
        new_leader: NodeId,
        /// The new one's voters: those of the source.
        new_members: Vec<NodeId>,
    },
    /// End the reservation of a split that the source's log has ruled out.
    AbandonSplit {
        /// The shard that is not split.
        source_shard_id: ShardId,
        /// The shard that is not made.
        new_shard_id: ShardId,
    },
    /// I-L14: end the reservation of a merge that the lower shard's log has
    /// ruled out.
    AbandonMerge {
        /// The merge's number.
        number: u64,
        /// The shard that keeps what it has.
        lower_shard_id: ShardId,
        /// The one above it.
        upper_shard_id: ShardId,
    },
    /// ADR-058 D2: a tenant's S3 access key. The secret is nowhere in here.
    RecordAccessKey {
        /// The tenant that whoever signs with the key is.
        tenant_id: OrgId,
        /// The key's id.
        id: String,
        /// The control-plane leader's wall clock.
        issued_ms: u64,
    },
    /// ADR-058 D2: end a tenant's S3 access key.
    RevokeAccessKey {
        /// The tenant whose key it is. Another tenant's is not touched.
        tenant_id: OrgId,
        /// The key's id.
        id: String,
    },
    /// ADR-059 D8: the rights of a namespace, sealed under its tenant's key.
    SetNamespaceRights {
        /// Whose namespace it is.
        tenant_id: OrgId,
        /// Which.
        namespace_id: NamespaceId,
        /// The change whose rights these take the place of. Nothing happens if
        /// it has others by now.
        replaces: Option<uuid::Uuid>,
        /// The rights.
        rights: SealedRecord,
    },
    /// ADR-059 D8: a tenant's settings, sealed under its key.
    SetTenantRights {
        /// The tenant.
        tenant_id: OrgId,
        /// As in `SetNamespaceRights`.
        replaces: Option<uuid::Uuid>,
        /// The settings.
        rights: SealedRecord,
    },
    /// ADR-059 D8: a new namespace with the list that it has from the start, and its
    /// name if a requester made it. The first four are as in `CreateNamespace`.
    MakeNamespace {
        /// Which.
        namespace_id: String,
        /// Whose it is.
        tenant_id: OrgId,
        /// A requester's has one.
        shards: Vec<ShardRecord>,
        /// A requester's has no policy.
        fidelity: NamespaceFidelity,
        /// Its list, if it has one of its own.
        rights: Option<SealedRecord>,
        /// What the requester calls it (`I-L7`). Its change tells who made it. An
        /// operator's has none.
        name: Option<SealedRecord>,
    },
    /// ADR-059 D2: a tenant's identity providers, sealed under its key.
    SetTenantProviders {
        /// The tenant.
        tenant_id: OrgId,
        /// As in `SetNamespaceRights`.
        replaces: Option<uuid::Uuid>,
        /// The providers.
        providers: SealedRecord,
    },
    /// ADR-059 D3: the same, together with services that people get Kerberos tickets for. One
    /// change, since the keys of both are counted by one counter.
    SetTenantServices {
        /// The tenant.
        tenant_id: OrgId,
        /// As in `SetTenantProviders`.
        replaces: Option<uuid::Uuid>,
        /// The providers.
        providers: SealedRecord,
        /// Each service that is changed, by its id. `None`: it goes.
        services: Vec<(uuid::Uuid, Option<SealedRecord>)>,
    },
    /// ADR-047 R3-13: a cluster admin asks to force out a dead node although
    /// other voters are missing. At the leader only: it has seen the certificate.
    ProposeForcedRemoval {
        /// What is asked. The entry's index is its number.
        request: super::forced::ForcedRequest,
    },
    /// ADR-047 R3-13: another cluster admin's answer. At the leader only.
    AnswerForcedRemoval {
        /// The request.
        number: u64,
        /// Who answers, from the certificate.
        admin: String,
        /// Yes or no.
        approve: bool,
        /// When, by the leader's clock.
        at_ms: u64,
    },
    /// `I-NG7`: a tenant's admin turns a switch for the records of its data operations.
    SetOperationRecords {
        /// The tenant.
        tenant_id: OrgId,
        /// The switch.
        change: kiseki_control::operation_records::RecordsChange,
    },
    /// `I-V4`: a tenant's admin says how long a read pin of a namespace may last.
    SetLongestPin {
        /// The tenant.
        tenant_id: OrgId,
        /// The namespace.
        namespace: kiseki_common::ids::NamespaceId,
        /// In milliseconds. `None` returns to the default, 0 lets nobody make one.
        longest_ms: Option<u64>,
    },
    /// `I-WA7`, `I-WA12`: an admin switches the advisory service on or off, or says how much of it a
    /// tenant may use.
    SetAdvisoryPolicy {
        /// The tenant whose admin it is. `None`: the cluster's.
        tenant: Option<OrgId>,
        /// What is changed.
        change: kiseki_control::advisory_policy::Change,
    },
    /// ADR-003 Rev 3: what a node still has under system keys that are being retired.
    RecordKeyCount {
        /// Whose disks they are. A node speaks only for itself.
        node: NodeId,
        /// What it found.
        counted: Counted,
        /// When the leader took it, by its clock.
        at_ms: u64,
    },
    /// `I-K14`: a tenant's admin says whether what is written from then on is compressed.
    SetCompression {
        /// The tenant.
        tenant_id: OrgId,
        /// Whether it is.
        on: bool,
    },
    /// `I-T2`: how much a tenant, or one of its namespaces, may take.
    SetQuota {
        /// Whose limits.
        whose: kiseki_control::quotas::Whose,
        /// What is changed.
        change: kiseki_control::quotas::Change,
    },
    /// `I-L6`: whether shards are split by themselves, and from when on.
    SetSplitsByItself {
        /// What is changed.
        change: super::by_itself::Change,
    },
    /// ADR-034 §2b: no node needs the log of a merged shard any more, so it goes.
    CloseMerged {
        /// The shard.
        shard_id: ShardId,
        /// What answers in its place.
        left: kiseki_log::counts::ClosedShard,
    },
    /// `I-O6`: whether the cluster is in maintenance, or a shard (ADR-025).
    SetMaintenance {
        /// Of this shard alone.
        shard_id: Option<ShardId>,
        /// It is from now on, or not any more.
        on: bool,
    },
    /// `I-L13`: which shards are merged by themselves (ADR-034 §4a). `None` stays.
    SetMergesByItself {
        /// Two that have less than this together, in per cent of each split ceiling. 0: none.
        below_pct: Option<u8>,
        /// After so long.
        after_hours: Option<u16>,
    },
    /// `I-L13`: which of them a tenant's admin wants to keep.
    KeepShards {
        /// The tenant, whose namespace it must be.
        tenant_id: OrgId,
        /// The namespace.
        namespace: NamespaceId,
        /// As in `SetMergesByItself`, if it is less. `None`: that alone counts.
        below_pct: Option<u8>,
    },
    /// `I-L10`: with how many shards the buckets begin that a tenant's admin makes (ADR-033 §1a).
    SetShardBounds {
        /// The tenant.
        tenant_id: OrgId,
        /// `None`: its admin makes none.
        bounds: Option<kiseki_control::first_shards::Bounds>,
    },
    /// `I-CC9`: what clients may keep on their disks (ADR-031 §12 K5).
    SetCachePolicy {
        /// The tenant whose admin it is. `None`: the cluster's.
        tenant: Option<OrgId>,
        /// What is changed.
        change: Vec<kiseki_control::cache_policy::Setting>,
    },
    /// ADR-028, "As built", P3: the nodes take the tenant's keys with this share from now on, or
    /// with one that was recorded before, and no others.
    RecordKeyShare {
        /// The tenant.
        tenant_id: OrgId,
        /// What tells the share.
        check: [u8; 32],
        /// When, ms since the epoch, by the clock of the node that leads.
        at_ms: u64,
    },
    /// `I-NG6c`: whether clients get the keys of a bucket's chunks (ADR-042 §10.1).
    SetCryptoBoundary {
        /// Whose bucket it is.
        tenant_id: OrgId,
        /// The bucket.
        namespace: NamespaceId,
        /// What is set.
        change: kiseki_control::crypto_boundary::Change,
    },
    /// An organization: what a cluster admin calls a tenant, and the tags it starts with (`I-K9`).
    CreateOrganization {
        /// The tenant. The leader draws its id.
        tenant_id: OrgId,
        /// Judged when the entry is applied, and not when it is read: an entry must always be
        /// readable.
        name: kiseki_control::organizations::OrganizationName,
        /// They apply to all that the tenant has.
        tags: Vec<kiseki_composition::namespace::ComplianceTag>,
    },
    // New commands go here, at the end: the Raft log is postcard, which
    // encodes a variant by its position.
}

/// How far a forwarding node's clock may be from the leader's for a command
/// that starts or ends an access window.
const FORWARD_SKEW_MS: u64 = 60_000;

impl ControlCommand {
    /// Take the time of an access request or answer from the leader's clock,
    /// `now_ms`, so that one clock sets every window. The forwarding node's
    /// own time is the check on it.
    ///
    /// # Errors
    /// If the two clocks disagree by more than a minute: one of them is wrong,
    /// and the window would open or close at a time nobody chose.
    pub fn stamped_by_leader(mut self, now_ms: u64) -> Result<Self, String> {
        let at = match &mut self {
            Self::RecordAccessRequest { request } => &mut request.requested_at_ms,
            Self::AnswerAccessRequest { at_ms, .. } => at_ms,
            Self::RecordKeyCount { counted, at_ms, .. } => {
                *at_ms = now_ms;
                if counted.began_ms > now_ms.saturating_add(AHEAD_MS) {
                    // One of the two clocks is wrong, and nobody can say how old the count is. What
                    // the node has found is there all the same, and what it said before is over.
                    counted.began_ms = now_ms;
                    counted.found.failed = true;
                }
                return Ok(self);
            }
            _ => return Ok(self),
        };
        if at.abs_diff(now_ms) > FORWARD_SKEW_MS {
            return Err(format!(
                "the forwarding node's clock and the control-plane leader's differ by {} s; \
                 correct them first",
                at.abs_diff(now_ms) / 1000
            ));
        }
        *at = now_ms;
        Ok(self)
    }
}

/// What a retention hold covers. Recorded for the namespace-precise
/// enforcement ADR-051 §1 owes; Alternative C does not read it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RetentionHoldScope {
    /// Every namespace of a tenant.
    Org(kiseki_common::ids::OrgId),
    /// One namespace.
    Namespace(String),
}

/// One retention hold in the control-plane state.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RetentionHoldRecord {
    /// What the hold covers.
    pub scope: RetentionHoldScope,
    /// The proposer's wall clock when the hold was placed.
    pub at_ms: u64,
    /// Requested lifetime; 0 means until released. Recorded only: a hold
    /// stays active until released (over-enforcing is permitted, ADR-051
    /// rev 2 decision 4; automatic expiry is owed).
    pub ttl_seconds: u64,
    /// Operator-supplied reason.
    pub reason: String,
}

impl RetentionHoldRecord {
    /// Whether `other` asks for the hold this is, whenever it was asked.
    #[must_use]
    pub fn same_hold(&self, other: &Self) -> bool {
        self.scope == other.scope
            && self.ttl_seconds == other.ttl_seconds
            && self.reason == other.reason
    }
}

/// Its `Display` names the command and what it is about: ids and the names
/// the control plane keeps (I-A3).
impl kiseki_audit::Auditable for ControlCommand {
    fn append_to(&self, text: &mut String) {
        text.push_str(&self.to_string());
    }
}

// I-K8-style courtesy: Display omits payload bytes (key ranges) so
// trace logs don't dump 32-byte boundaries on every consensus event.
// What it prints is in the audit log too: ids and control-plane names only.
impl std::fmt::Display for ControlCommand {
    #[allow(clippy::too_many_lines)] // one arm per command
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CreateNamespace {
                namespace_id,
                shards,
                ..
            } => write!(
                f,
                "CreateNamespace(ns={namespace_id}, shards={})",
                shards.len()
            ),
            // Not its name, and not whom its list lets in.
            Self::MakeNamespace {
                namespace_id: ns, ..
            } => write!(f, "MakeNamespace(ns={ns})"),
            Self::RecordSplit {
                namespace_id: ns,
                source_shard_id: src,
                new_shard_id: new,
                ..
            } => write!(f, "RecordSplit(ns={ns}, src={:?}, new={:?})", src.0, new.0),
            Self::PrepareSplit {
                namespace_id: ns,
                source_shard_id: src,
                new_shard_id: new,
                ..
            } => write!(f, "PrepareSplit(ns={ns}, src={:?}, new={:?})", src.0, new.0),
            Self::AbandonSplit {
                source_shard_id,
                new_shard_id,
            } => {
                let (src, new) = (source_shard_id.0, new_shard_id.0);
                write!(f, "AbandonSplit(src={src:?}, new={new:?})")
            }
            Self::RecordMerge {
                number,
                lower_shard_id: lower,
                upper_shard_id: upper,
            } => write!(f, "RecordMerge({number}, {:?} into {:?})", lower.0, upper.0),
            Self::PrepareMerge {
                lower_shard_id: lower,
                upper_shard_id: upper,
            } => write!(f, "PrepareMerge({:?} into {:?})", lower.0, upper.0),
            Self::AbandonMerge {
                number,
                lower_shard_id: lower,
                upper_shard_id: upper,
            } => write!(
                f,
                "AbandonMerge({number}, {:?} into {:?})",
                lower.0, upper.0
            ),
            Self::UpsertNodeInventory { node_id, inventory } => write!(
                f,
                "UpsertNodeInventory(node={:?}, devices={})",
                node_id.0,
                inventory.devices.len()
            ),
            Self::SetPlacementPolicy { policy, .. } => {
                write!(f, "SetPlacementPolicy(tiers={})", policy.tiers.len())
            }
            Self::SetWorkloadParams { params, .. } => write!(
                f,
                "SetWorkloadParams(avg_file_bytes={}, R={}, headroom_pct={})",
                params.avg_file_bytes, params.metadata_replication, params.fast_headroom_pct,
            ),
            Self::SetNodeEvicted { node_id } => write!(f, "SetNodeEvicted(node={})", node_id.0),
            Self::SetRetentionHold { hold_id, .. } => write!(f, "SetRetentionHold(id={hold_id})"),
            Self::ReleaseRetentionHold { hold_id } => {
                write!(f, "ReleaseRetentionHold(id={hold_id})")
            }
            Self::RecordAccessRequest { request } => {
                write!(f, "RecordAccessRequest(id={})", request.id)
            }
            Self::AnswerAccessRequest {
                request_id,
                approve,
                ..
            } => write!(f, "AnswerAccessRequest(id={request_id}, approve={approve})"),
            Self::SetClusterProfile { profile } => write!(f, "SetClusterProfile({profile})"),
            Self::RecordTenantTags { tenant_id, tags } => {
                let (org, tags) = (tenant_id.0, tags.len());
                write!(f, "RecordTenantTags(org={org}, tags={tags})")
            }
            Self::RecordAccessKey {
                tenant_id: OrgId(org),
                id,
                ..
            } => write!(f, "RecordAccessKey(org={org}, id={id})"),
            Self::RevokeAccessKey {
                tenant_id: OrgId(org),
                id,
            } => write!(f, "RevokeAccessKey(org={org}, id={id})"),
            Self::SetNamespaceRights {
                tenant_id: OrgId(org),
                namespace_id: NamespaceId(ns),
                rights,
                ..
            } => write!(
                f,
                "SetNamespaceRights(org={org}, ns={ns}, change={})",
                rights.set_by()
            ),
            Self::SetTenantRights {
                tenant_id: OrgId(org),
                rights,
                ..
            } => write!(f, "SetTenantRights(org={org}, change={})", rights.set_by()),
            Self::SetTenantProviders {
                tenant_id: OrgId(org),
                providers,
                ..
            } => {
                let change = providers.set_by();
                write!(f, "SetTenantProviders(org={org}, change={change})")
            }
            Self::SetTenantServices {
                tenant_id: OrgId(org),
                providers,
                services,
                ..
            } => {
                let (change, n) = (providers.set_by(), services.len());
                write!(f, "SetTenantServices(org={org}, change={change}, {n})")
            }
            Self::ProposeForcedRemoval { request } => {
                write!(f, "ProposeForcedRemoval(node={})", request.node.0)
            }
            Self::AnswerForcedRemoval {
                number, approve, ..
            } => write!(f, "AnswerForcedRemoval({number}, approve={approve})"),
            Self::SetOperationRecords {
                tenant_id: OrgId(org),
                change,
            } => write!(f, "SetOperationRecords(org={org}, {change:?})"),
            Self::SetLongestPin {
                namespace,
                longest_ms,
                ..
            } => write!(f, "SetLongestPin(ns={}, ms={longest_ms:?})", namespace.0),
            Self::SetAdvisoryPolicy { tenant, change } => {
                let org = tenant.map(|OrgId(org)| org);
                write!(f, "SetAdvisoryPolicy(org={org:?}, {change:?})")
            }
            Self::RecordKeyCount { node, counted, .. } => {
                let (id, found) = (counted.retirement, counted.found);
                write!(
                    f,
                    "RecordKeyCount(node={}, retirement={id}, {found:?})",
                    node.0
                )
            }
            Self::SetCompression {
                tenant_id: OrgId(org),
                on,
            } => write!(f, "SetCompression(org={org}, on={on})"),
            Self::SetQuota { whose, change } => write!(f, "SetQuota({whose:?}, {change:?})"),
            Self::SetSplitsByItself { change } => write!(f, "SetSplitsByItself({change:?})"),
            Self::CloseMerged {
                shard_id: ShardId(shard),
                ..
            } => write!(f, "CloseMerged(shard={shard})"),
            Self::SetMaintenance { shard_id, on } => {
                let shard = shard_id.map(|s| s.0);
                write!(f, "SetMaintenance(shard={shard:?}, on={on})")
            }
            Self::SetMergesByItself {
                below_pct,
                after_hours,
            } => write!(
                f,
                "SetMergesByItself(below={below_pct:?}, after={after_hours:?})"
            ),
            Self::KeepShards {
                namespace,
                below_pct,
                ..
            } => write!(f, "KeepShards(ns={}, below={below_pct:?})", namespace.0),
            Self::SetShardBounds { tenant_id, bounds } => {
                write!(f, "SetShardBounds(tenant={}, {bounds:?})", tenant_id.0)
            }
            Self::SetCachePolicy { tenant, change } => {
                let whose = tenant.map_or_else(|| "cluster".into(), |of| of.0.to_string());
                write!(f, "SetCachePolicy(of={whose}, {change:?})")
            }
            Self::RecordKeyShare { tenant_id, .. } => {
                write!(f, "RecordKeyShare(tenant={})", tenant_id.0)
            }
            Self::SetCryptoBoundary {
                namespace, change, ..
            } => write!(f, "SetCryptoBoundary(ns={}, {change:?})", namespace.0),
            // Not its name.
            Self::CreateOrganization {
                tenant_id, tags, ..
            } => {
                let (org, tags) = (tenant_id.0, tags.len());
                write!(f, "CreateOrganization(org={org}, tags={tags})")
            }
            Self::SetReadStaleness {
                namespace_id,
                max_age_ms,
            } => write!(f, "SetReadStaleness(ns={namespace_id}, ms={max_age_ms:?})"),
            Self::SetNodeDraining {
                node_id: NodeId(node),
                draining,
            } => write!(f, "SetNodeDraining(node={node}, draining={draining})"),
        }
    }
}

/// Full gateway-side namespace fidelity, carried in
/// `ControlCommand::CreateNamespace` (PR #232 review blocker).
///
/// These are the `kiseki_composition::namespace::Namespace` fields
/// beyond identity (`id` / `tenant_id` / `shard_id`): they drive
/// write-path behavior (`tier_policy` → device-class spill order,
/// `size_band_pools` → `select_pool_for_write`) and access semantics
/// (`read_only`, `versioning_enabled`, `compliance_tags`). Carrying
/// them through consensus means restart log replay and snapshot
/// install re-register namespaces with the exact creation-time
/// policy — the gateway's volatile namespace map is fully
/// reconstructible from the control-plane Raft alone.
///
/// `Default` = the defaults `register_new_namespace` uses for
/// first-touch namespaces (no policy, writable, unversioned).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct NamespaceFidelity {
    /// Whether the namespace is read-only.
    pub read_only: bool,
    /// Whether object versioning is enabled.
    pub versioning_enabled: bool,
    /// Compliance tags applied at the namespace level.
    pub compliance_tags: Vec<kiseki_composition::namespace::ComplianceTag>,
    /// Placement-tier policy (ADR-045 §D3). Empty = default
    /// fastest-fit.
    pub tier_policy: Vec<kiseki_composition::namespace::TierQuota>,
    /// Per-size-band pool selector (ADR-024 amendment). Empty =
    /// cluster default chain.
    pub size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools,
}

impl NamespaceFidelity {
    /// Build the full composition `Namespace` this fidelity plus the
    /// given identity describes.
    #[must_use]
    pub fn to_namespace(
        &self,
        id: kiseki_common::ids::NamespaceId,
        tenant_id: OrgId,
        shard_id: ShardId,
    ) -> kiseki_composition::namespace::Namespace {
        kiseki_composition::namespace::Namespace {
            id,
            tenant_id,
            shard_id,
            read_only: self.read_only,
            versioning_enabled: self.versioning_enabled,
            compliance_tags: self.compliance_tags.clone(),
            tier_policy: self.tier_policy.clone(),
            size_band_pools: self.size_band_pools.clone(),
            // I-CS2: not replicated yet. Control Raft entries are postcard,
            // so a field added to this struct would break replay of every
            // existing `CreateNamespace` entry; it needs its own command.
            read_staleness_pref_ms: None,
        }
    }
}

/// One shard's entry in the namespace map at the moment of a
/// `CreateNamespace` command. Carried in the command (rather than
/// computed in the apply hook) so the state machine stays free of
/// placement policy and apply remains deterministic.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShardRecord {
    /// Stable shard id.
    pub shard_id: ShardId,
    /// Inclusive lower bound of the 256-bit key range.
    pub range_start: [u8; 32],
    /// Exclusive upper bound of the 256-bit key range.
    pub range_end: [u8; 32],
    /// Best-effort leader placement.
    pub leader_node: NodeId,
    /// The shard's Raft voters (D28g, ADR-026). Empty means every node: the
    /// bootstrap shard, and records written before members were placed.
    #[serde(default)]
    pub members: Vec<NodeId>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window runs by the leader's clock. A forwarding node whose clock
    /// disagrees is refused rather than believed or overruled.
    #[test]
    fn the_leaders_clock_stamps_access_commands() {
        let now = 10_000_000;
        let answer = |at_ms| ControlCommand::AnswerAccessRequest {
            request_id: "r".into(),
            approve: true,
            at_ms,
        };
        for at in [now - 60_000, now + 60_000] {
            assert_eq!(answer(at).stamped_by_leader(now), Ok(answer(now)));
        }
        for at in [now - 60_001, now + 60_001] {
            assert!(answer(at).stamped_by_leader(now).is_err());
        }
        let hold = ControlCommand::ReleaseRetentionHold {
            hold_id: "h".into(),
        };
        assert_eq!(hold.clone().stamped_by_leader(now), Ok(hold));
    }
}
