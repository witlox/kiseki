//! gRPC `StorageAdminService` (ADR-025).
//!
//! Operator-facing API for storage subsystem management — devices,
//! pools, shards, tuning parameters, observability streams, and
//! repair / scrub. Disjoint from `AdminService` (snapshots, ADR-016)
//! and `ControlService` (tenant-facing).
//!
//! Workstream tracking: every RPC body either implements its W2-W7
//! behavior or returns `Status::unimplemented` with a message naming
//! the workstream that will land it. The inline `tests` module has
//! one test per RPC — real-impl tests for landed RPCs and
//! `_unimplemented_until_w*` tests for pending ones. See
//! `specs/implementation/adr-025-storage-admin-api.md`.

use kiseki_audit::{audit_text, AuditText, Named, Principal, Reported, Typed};
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use kiseki_chunk::evacuation::{EvacuationProgress, EvacuationRegistry};
use kiseki_chunk::pool::{AffinityPool, DeviceClass, DurabilityStrategy, PoolDevice};
use kiseki_chunk_cluster::maintenance::MaintenanceMode;
use kiseki_chunk_cluster::repair_tracker::{
    RepairRecord, RepairState, RepairTracker, RepairTrigger,
};
use kiseki_chunk_cluster::scrub_scheduler::ScrubScheduler;
use kiseki_common::ids::{ChunkId, ShardId};
use kiseki_control::control_audit::reason;
use kiseki_log::traits::LogOps;
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::storage_admin_service_server::StorageAdminService;
use prometheus::IntCounterVec;
use tonic::codegen::tokio_stream::Stream;
use tonic::{Code, Request, Response, Status};

use crate::pool_overrides::{PoolMutationDeps, PoolThresholds};

/// Handler for `StorageAdminService`. Holds `Arc` deps each RPC
/// needs. Optional fields cover the W4-W7 surfaces — left `None`
/// today so the W2 read-only impls work without dragging in the
/// rest of the runtime.
pub struct StorageAdminGrpc {
    /// Local-node chunk ops — drives `snapshot_pools()` and
    /// `find_device()` for `ListPools` / `GetPool` / `ListDevices` /
    /// `GetDevice` / `ClusterStatus`.
    chunk_store: Option<Arc<dyn kiseki_chunk::AsyncChunkOps>>,
    /// Voting member node ids — drives `ClusterStatus.node_count`
    /// and `AdminShardInfo.members`. Empty for a single-node cluster.
    cluster_nodes: Vec<u64>,
    /// This node's id — used for `leader_node` best-effort when no
    /// raft membership query is wired (W5 will replace this with a
    /// real raft handle).
    self_node_id: u64,
    /// Bootstrap shard id — the single shard the cluster today
    /// runs. W5's `SplitShard` adds dynamic enumeration via the
    /// cluster control shard's state.
    bootstrap_shard: ShardId,
    /// Repair history ring. `None` for a runtime that hasn't yet
    /// wired the scrub scheduler — in that case `ListRepairs`
    /// returns an empty list (no records yet, not "unimplemented").
    repair_tracker: Option<Arc<RepairTracker>>,
    /// Cluster audit log (ADR-057 §1, admin-triggered chunk repair).
    /// `None` in unit tests and in callers that do not attach one —
    /// emission is then skipped, never fabricated. Distinct from
    /// `repair_tracker`: that ring is operational history served by
    /// `ListRepairs`, bounded and node-local, while this is the
    /// append-only compliance trail.
    audit: Option<Arc<dyn kiseki_audit::AuditOps + Send + Sync>>,
    /// Cluster-wide tuning parameters store (ADR-025 W3). `None`
    /// in unit tests / `from_runtime` callers that pre-date the
    /// wiring — `GetTuningParams` / `SetTuningParams` then return
    /// `FailedPrecondition` instead of falling through to
    /// `Unimplemented` so the caller knows the dep is missing
    /// rather than the RPC.
    tuning: Option<crate::tuning::TuningStore>,
    /// Per-shard maintenance flag store (ADR-025 W4). `None` =
    /// `SetShardMaintenance` returns `FailedPrecondition`.
    maintenance: Option<Arc<MaintenanceMode>>,
    /// In-flight evacuation registry (ADR-025 W4). `None` =
    /// `CancelEvacuation` returns `FailedPrecondition`.
    evacuations: Option<Arc<EvacuationRegistry>>,
    /// Fetches the signing keys of identity providers (ADR-059 D2). `None`: the operator
    /// permits no host.
    provider_keys: Option<Arc<crate::cluster_control::provider_keys::ProviderKeys>>,
    /// Buckets' policies, for clients of other nodes (ADR-059 D9).
    policies: Option<Arc<crate::cluster_control::policies::PolicyChanges>>,
    /// ADR-047 R3-13: the requests to force a node out, and what this node's shards lack.
    forced: Option<Forced>,
    /// Whether the cluster runs under the production profile. Production
    /// refuses a plaintext `SubmitControlCommand` (D41).
    production: bool,
    /// On-demand scrub trigger (ADR-025 W4). `None` =
    /// `TriggerScrub` / `RepairChunk` return `FailedPrecondition`
    /// (which is what a single-node cluster sees today since the
    /// scrub scheduler is wired only when fabric peers exist).
    scrub: Option<Arc<ScrubScheduler>>,
    /// Per-pool overrides + rebalance tracker (ADR-025 W5).
    /// `None` = `SetPoolThresholds` / `RebalancePool` return
    /// `FailedPrecondition`.
    pool_mutations: Option<PoolMutationDeps>,
    /// Log store handle for `SplitShard` / `MergeShards`
    /// (ADR-025 W5). `None` = those RPCs return
    /// `FailedPrecondition`.
    log_store: Option<Arc<dyn LogOps + Send + Sync>>,
    /// Control-plane Raft store for cluster-wide topology
    /// consensus (ADR-033 §4). When `Some`, `SplitShard` prepares the
    /// split there, and every node opens the new shard on apply (§3a).
    /// `None` falls back to the legacy direct-`LogOps` path (single-node
    /// only).
    cluster_control: Option<Arc<crate::cluster_control::OpenRaftControlStore>>,
    /// The leader side of audit forwarding (D38b S3d). `None` until the
    /// replicated audit group runs on this node (step 2d).
    audit_forward: Option<Arc<crate::audit_forward::AuditForwardHandler>>,
    /// The leader's side of the records of operations.
    operation_records: Option<crate::operation_records::OperationRecords>,
    /// Concrete `RaftShardStore` handle: who leads a shard, and its
    /// voters. Required when `cluster_control` is wired.
    raft_store: Option<Arc<kiseki_log::RaftShardStore>>,
    /// Node id → data-port `host:port` map for forwarding admin
    /// RPCs to the control-plane leader. Same shape as
    /// `cfg.fabric_peers` — the data-path gRPC port is where
    /// `StorageAdminService` is mounted, so the same address works.
    /// Empty vec disables forwarding (single-node).
    admin_peers: Vec<(u64, String)>,
    /// Control-plane metrics — used by the forwarding paths so the
    /// `kiseki_cluster_control_leader_forwarded_total` counter ticks
    /// on every non-leader admin RPC.
    cluster_control_metrics: Option<Arc<crate::cluster_control::ClusterControlMetrics>>,
    /// This node's fabric client identity and the cluster CA, for
    /// node-to-node admin calls when the data port runs mTLS. `None` on a
    /// plaintext cluster.
    peer_tls: Option<tonic::transport::ClientTlsConfig>,
    /// Event broker channels for `DeviceHealth` / `IOStats`
    /// (ADR-025 W7). `None` = both streaming RPCs return
    /// `FailedPrecondition`.
    event_streams: Option<crate::event_streams::EventStreams>,
    /// `kiseki_storage_admin_calls_total{rpc, outcome}` counter,
    /// shared with the global Prometheus registry. `None` in unit
    /// tests — RPC handlers no-op the counter bump in that case.
    calls_total: Option<Arc<IntCounterVec>>,
}

impl Default for StorageAdminGrpc {
    fn default() -> Self {
        Self::for_tests()
    }
}

/// See [`StorageAdminGrpc::with_forced_removals`].
struct Forced {
    admin: Arc<crate::cluster_control::forced::admin::ForcedAdmin>,
    shards: Arc<crate::cluster_control::forced::admin::ClusterShards>,
}

impl StorageAdminGrpc {
    /// Construct for the production runtime. W2 wires the live
    /// chunk store + cluster membership; W4 onwards adds the rest.
    #[must_use]
    pub fn from_runtime() -> Self {
        // W1 default — empty deps; runtime wires real ones via the
        // builder methods. Kept as a back-compat constructor while
        // run_main migrates to `with_chunk_store`/`with_cluster`/etc.
        Self::for_tests()
    }

    /// Construct with no deps wired — `for_tests` because that's all
    /// it's used for. Returns either an "empty cluster" successful
    /// response (read-only RPCs) or `UNIMPLEMENTED` (W3-W7 RPCs).
    #[must_use]
    pub fn for_tests() -> Self {
        Self {
            chunk_store: None,
            cluster_nodes: Vec::new(),
            self_node_id: 0,
            bootstrap_shard: ShardId(uuid::Uuid::nil()),
            repair_tracker: None,
            audit: None,
            tuning: None,
            maintenance: None,
            evacuations: None,
            provider_keys: None,
            policies: None,
            forced: None,
            production: false,
            scrub: None,
            pool_mutations: None,
            log_store: None,
            cluster_control: None,
            audit_forward: None,
            operation_records: None,
            raft_store: None,
            admin_peers: Vec::new(),
            cluster_control_metrics: None,
            peer_tls: None,
            event_streams: None,
            calls_total: None,
        }
    }

    /// Builder: attach the local chunk store. Required for `ListPools` /
    /// `GetPool` / `ListDevices` / `GetDevice` / `ClusterStatus` / `PoolStatus`.
    #[must_use]
    pub fn with_chunk_store(mut self, store: Arc<dyn kiseki_chunk::AsyncChunkOps>) -> Self {
        self.chunk_store = Some(store);
        self
    }

    /// Builder: attach the cluster membership view.
    #[must_use]
    pub fn with_cluster(mut self, cluster_nodes: Vec<u64>, self_node_id: u64) -> Self {
        self.cluster_nodes = cluster_nodes;
        self.self_node_id = self_node_id;
        self
    }

    /// Refuse to split a shard with data (#223). The new shard gets a replay of
    /// half of the log, and that half gives names away again: an object that was
    /// overwritten or deleted comes back if what replaced it, or its successor's
    /// name, is in the other half (I-L8). A payload is sealed, so a delta
    /// that names nothing cannot be told apart.
    async fn refuse_data(log: &dyn LogOps, shard: ShardId, tip: u64) -> Result<(), Status> {
        const BATCH: usize = 1024;
        for from in (1..=tip).step_by(BATCH) {
            let deltas = log
                .read_deltas(kiseki_log::traits::ReadDeltasRequest {
                    shard_id: shard,
                    from: kiseki_common::ids::SequenceNumber(from),
                    to: kiseki_common::ids::SequenceNumber((from + BATCH as u64 - 1).min(tip)),
                })
                .await
                .map_err(|e| Status::internal(format!("split: read source: {e}")))?;
            let data = |d: &kiseki_log::delta::Delta| {
                d.header.operation != kiseki_log::delta::OperationType::NamespaceCreate
            };
            if deltas.iter().any(data) {
                return Err(Status::failed_precondition(format!(
                    "shard {} has data, and a split would bring back what was \
                     overwritten or deleted (#223)",
                    shard.0
                )));
            }
        }
        Ok(())
    }

    /// Builder: attach the bootstrap shard id (the single shard the
    /// cluster runs today). W5's `SplitShard` will add dynamic
    /// enumeration; for now `ListShards` returns this single entry.
    #[must_use]
    pub fn with_bootstrap_shard(mut self, shard: ShardId) -> Self {
        self.bootstrap_shard = shard;
        self
    }

    /// Builder: attach the repair history ring shared with the scrub
    /// scheduler. Required for `ListRepairs` to return real data;
    /// without it the RPC returns an empty list.
    #[must_use]
    pub fn with_repair_tracker(mut self, tracker: Arc<RepairTracker>) -> Self {
        self.repair_tracker = Some(tracker);
        self
    }

    /// Builder: attach the cluster-wide tuning parameters store
    /// (ADR-025 W3). Required for `GetTuningParams` /
    /// `SetTuningParams` — without it both RPCs return
    /// `FailedPrecondition`.
    #[must_use]
    pub fn with_tuning_store(mut self, tuning: crate::tuning::TuningStore) -> Self {
        self.tuning = Some(tuning);
        self
    }

    /// Builder: attach the per-shard maintenance flag store
    /// (ADR-025 W4). Same handle is wired into
    /// `ClusterChunkServer::with_maintenance` so the admin RPC
    /// flips the same atomic the write path consults.
    #[must_use]
    pub fn with_maintenance(mut self, m: Arc<MaintenanceMode>) -> Self {
        self.maintenance = Some(m);
        self
    }

    /// Builder: attach the in-flight evacuation registry
    /// (ADR-025 W4). The orchestrator that starts an evacuation
    /// (W5 `EvacuateDevice`) registers each progress handle here;
    /// the admin RPC looks up by id to cancel.
    #[must_use]
    pub fn with_evacuations(mut self, r: Arc<EvacuationRegistry>) -> Self {
        self.evacuations = Some(r);
        self
    }

    /// Builder: attach the scrub scheduler (ADR-025 W4). Required
    /// for `TriggerScrub` and `RepairChunk` — both return
    /// `FailedPrecondition` without it.
    #[must_use]
    pub fn with_scrub(mut self, s: Arc<ScrubScheduler>) -> Self {
        self.scrub = Some(s);
        self
    }

    /// I-T4c: run a cluster admin's pool modification under audit, with
    /// the admin's identity. System-scoped for now: routing it to each
    /// affected tenant's shard needs a pool -> tenant map that does not
    /// exist (owed, D30a). The Lean lemma `I_T4c` requires the record.
    async fn audit_pool_modification<T, Fut>(
        &self,
        admin: &str,
        action: AuditText,
        effect: Fut,
        detail: impl FnOnce(&T) -> AuditText,
    ) -> Result<T, Status>
    where
        Fut: std::future::Future<Output = Result<T, Status>>,
    {
        self.audited(admin, None, action, effect, detail).await
    }

    /// I-D2: run a device state transition a cluster admin caused under
    /// audit, with the admin's identity. Only the transitions the shipped
    /// code makes are recorded: joining a pool and removal.
    async fn audit_device_transition<T, Fut>(
        &self,
        admin: &str,
        action: AuditText,
        effect: Fut,
    ) -> Result<T, Status>
    where
        Fut: std::future::Future<Output = Result<T, Status>>,
    {
        self.audited(admin, None, action, effect, |_| AuditText::default())
            .await
    }

    /// An immediate-class admin action under audit (`theorem.md` §4 (A)
    /// route (a); D29d(d), 2026-12-19):
    ///
    /// 1. `"<action>: requested"` is appended and awaited *before* the
    ///    effect. If the audit log cannot take it, the effect is not
    ///    attempted and the caller gets `UNAVAILABLE`.
    /// 2. The effect runs.
    /// 3. `"<action>: applied"` or `"<action>: refused: <reason>"` is
    ///    appended. A failure here is logged, not returned: the effect has
    ///    already happened, and the trail shows the request with no
    ///    outcome.
    ///
    /// The records go in `tenant`'s trail, if the action is on one tenant's
    /// data. Without an audit store wired (tests, tools) the effect just runs.
    async fn audited<T, Fut>(
        &self,
        admin: &str,
        tenant: Option<kiseki_common::ids::OrgId>,
        action: AuditText,
        effect: Fut,
        detail: impl FnOnce(&T) -> AuditText,
    ) -> Result<T, Status>
    where
        Fut: std::future::Future<Output = Result<T, Status>>,
    {
        let Some(audit) = self.audit.as_ref() else {
            return effect.await;
        };
        audit
            .append_committed(self.admin_record(admin, tenant, audit_text![action, ": requested"]))
            .await
            .map_err(|e| Status::unavailable(format!("audit log: {e}; {action} not attempted")))?;
        let result = effect.await;
        let outcome = match &result {
            Ok(t) => match detail(t) {
                d if d.is_empty() => audit_text![action, ": applied"],
                d => audit_text![action, ": applied (", d, ")"],
            },
            Err(status) => audit_text![action, ": refused: ", Reported(reason(status))],
        };
        if let Err(e) = audit
            .append_committed(self.admin_record(admin, tenant, outcome))
            .await
        {
            tracing::warn!(
                error = %e,
                action = %action,
                "audit: outcome record failed; the trail shows the request with no outcome",
            );
        }
        result
    }

    /// D41 step 4 (I-A7, route (a)): the leader's own record of a command a
    /// storage node forwards, committed before it is proposed. The node that
    /// took the request records it as well; this one stands when that node
    /// did not, and names the node by its certificate. It claims no outcome.
    async fn record_relay(
        &self,
        state: &crate::cluster_control::ControlStateMachine,
        fabric_id: Option<&str>,
        cmd: &crate::cluster_control::ControlCommand,
    ) -> Result<(), Status> {
        let Some(audit) = self.audit.as_ref() else {
            return if self.production {
                Err(Status::unavailable(format!(
                    "SubmitControlCommand: no audit log; {cmd} not proposed"
                )))
            } else {
                Ok(())
            };
        };
        let actor = fabric_id.map_or_else(
            || "unauthenticated (no TLS)".to_owned(),
            |id| format!("{}/{id}", kiseki_transport::roles::ROLE_FABRIC),
        );
        let (event_type, tenant, what) = relayed(state, self.log_store.as_deref(), cmd).await;
        audit
            .append_committed(kiseki_audit::event::AuditEvent {
                event_type,
                ..self.admin_record(
                    &actor,
                    tenant,
                    audit_text!["relayed: ", what, ": requested"],
                )
            })
            .await
            .map_err(|e| {
                Status::unavailable(format!(
                    "SubmitControlCommand: audit log: {e}; {cmd} not proposed"
                ))
            })
    }

    /// An `AdminAction` event for `actor`, in `tenant`'s trail or the system
    /// one, timestamp left for the store to fill.
    fn admin_record(
        &self,
        actor: &str,
        tenant: Option<kiseki_common::ids::OrgId>,
        description: AuditText,
    ) -> kiseki_audit::event::AuditEvent {
        kiseki_audit::event::AuditEvent {
            sequence: kiseki_common::ids::SequenceNumber(0),
            timestamp: kiseki_common::time::DeltaTimestamp {
                hlc: kiseki_common::time::HybridLogicalClock {
                    physical_ms: 0,
                    logical: 0,
                    node_id: kiseki_common::ids::NodeId(self.self_node_id),
                },
                wall: kiseki_common::time::WallTime {
                    millis_since_epoch: 0,
                    timezone: "UTC".into(),
                },
                quality: kiseki_common::time::ClockQuality::Ntp,
            },
            event_type: kiseki_audit::event::AuditEventType::AdminAction,
            tenant_id: tenant,
            actor: audit_text![Principal(actor)],
            description,
            origin_node: None,
        }
    }

    /// Record an administrator-initiated action in the cluster audit log.
    ///
    /// System-scoped (`tenant_id: None`): a chunk is not attributable to a
    /// single tenant here, and ADR-051's `chunk_id -> {namespace}` reverse
    /// index — the structure that would make attribution possible — is not
    /// built yet. Attributing to a guessed tenant would be worse than
    /// leaving it cluster-scoped, since `tenant_export` would then carry a
    /// claim about a tenant that may not own the chunk.
    ///
    /// The timestamp is left at epoch zero: `AuditOps::append` fills it
    /// centrally (ADR-057 §4).
    fn audit_admin_action(&self, description: AuditText) {
        let Some(audit) = self.audit.as_ref() else {
            return;
        };
        audit.append(kiseki_audit::event::AuditEvent {
            sequence: kiseki_common::ids::SequenceNumber(0),
            timestamp: kiseki_common::time::DeltaTimestamp {
                hlc: kiseki_common::time::HybridLogicalClock {
                    physical_ms: 0,
                    logical: 0,
                    node_id: kiseki_common::ids::NodeId(self.self_node_id),
                },
                wall: kiseki_common::time::WallTime {
                    millis_since_epoch: 0,
                    timezone: "UTC".into(),
                },
                quality: kiseki_common::time::ClockQuality::Ntp,
            },
            event_type: kiseki_audit::event::AuditEventType::AdminAction,
            tenant_id: None,
            actor: "storage-admin-rpc".into(),
            description,
            origin_node: None,
        });
    }

    /// Builder: attach the cluster audit log so admin actions that change
    /// stored data are recorded (ADR-057 §1).
    #[must_use]
    pub fn with_audit(mut self, audit: Arc<dyn kiseki_audit::AuditOps + Send + Sync>) -> Self {
        self.audit = Some(audit);
        self
    }

    /// Builder: attach the per-pool overrides + rebalance tracker
    /// (ADR-025 W5). Required for `SetPoolThresholds` and
    /// `RebalancePool`.
    #[must_use]
    pub fn with_pool_mutations(mut self, deps: PoolMutationDeps) -> Self {
        self.pool_mutations = Some(deps);
        self
    }

    /// Builder: attach the log store handle for shard split /
    /// merge (ADR-025 W5). Required for `SplitShard` and
    /// `MergeShards`.
    #[must_use]
    pub fn with_log_store(mut self, log: Arc<dyn LogOps + Send + Sync>) -> Self {
        self.log_store = Some(log);
        self
    }

    /// Builder: attach the control-plane Raft store (ADR-033 §4).
    /// When wired, `SplitShard` / `MergeShards` go through the
    /// control-plane consensus layer so every node creates the
    /// new per-shard Raft group locally on apply.
    /// Node-to-node admin calls (forwarding to a shard or control-plane
    /// leader) dial the peer's data port with this TLS client config: the
    /// cluster CA and this node's fabric certificate (ADR-025, 2026-12-15
    /// amendment). Without it they dial plaintext.
    #[must_use]
    pub fn with_peer_tls(mut self, tls: tonic::transport::ClientTlsConfig) -> Self {
        self.peer_tls = Some(tls);
        self
    }

    /// Builder: the cluster's profile (D41). Unset means dev/test posture,
    /// which only tests rely on; the runtime always sets it.
    #[must_use]
    pub fn with_production_profile(mut self, production: bool) -> Self {
        self.production = production;
        self
    }

    /// Builder: serve `RefreshProviderKeys` through `keys` (ADR-059 D2).
    #[must_use]
    pub(crate) fn with_provider_keys(
        mut self,
        keys: Arc<crate::cluster_control::provider_keys::ProviderKeys>,
    ) -> Self {
        self.provider_keys = Some(keys);
        self
    }

    /// Builder: serve `ChangePolicyFor` through `policies` (ADR-059 D9).
    #[must_use]
    pub(crate) fn with_policies(
        mut self,
        policies: Arc<crate::cluster_control::policies::PolicyChanges>,
    ) -> Self {
        self.policies = Some(policies);
        self
    }

    /// Builder: serve the calls of a forced removal (ADR-047 R3-13).
    #[must_use]
    pub(crate) fn with_forced_removals(
        mut self,
        admin: Arc<crate::cluster_control::forced::admin::ForcedAdmin>,
        shards: Arc<crate::cluster_control::forced::admin::ClusterShards>,
    ) -> Self {
        self.forced = Some(Forced { admin, shards });
        self
    }

    fn forced(&self) -> Result<&Forced, Status> {
        self.forced
            .as_ref()
            .ok_or_else(|| Status::unimplemented("a server of one node has no voter to force out"))
    }

    /// An internal `rpc` is for the other nodes.
    fn only_a_node<T>(&self, req: &Request<T>, rpc: &str) -> Result<(), Status> {
        let fabric_id = fabric_caller(req, rpc)?;
        let voters = self.cluster_control.as_ref().map(|c| c.voters());
        let voters = voters.unwrap_or_default();
        let id = fabric_id.as_deref();
        admit_node(rpc, id, self.production, &voters, self.self_node_id).map(drop)
    }

    /// Builder: serve `ForwardAuditEvent` through `handler` (D38b S3d).
    #[must_use]
    #[allow(dead_code)] // First production caller: step 2d.
    pub fn with_audit_forward(
        mut self,
        handler: Arc<crate::audit_forward::AuditForwardHandler>,
    ) -> Self {
        self.audit_forward = Some(handler);
        self
    }

    /// Builder: answer `OperationRecords` (`I-NG7`).
    #[must_use]
    pub fn with_operation_records(
        mut self,
        records: crate::operation_records::OperationRecords,
    ) -> Self {
        self.operation_records = Some(records);
        self
    }

    #[must_use]
    pub fn with_cluster_control(
        mut self,
        ctrl: Arc<crate::cluster_control::OpenRaftControlStore>,
        raft_store: Arc<kiseki_log::RaftShardStore>,
        admin_peers: Vec<(u64, String)>,
        metrics: Arc<crate::cluster_control::ClusterControlMetrics>,
    ) -> Self {
        self.cluster_control = Some(ctrl);
        self.raft_store = Some(raft_store);
        self.admin_peers = admin_peers;
        self.cluster_control_metrics = Some(metrics);
        self
    }

    /// Builder: attach the event broker channels for the
    /// streaming RPCs (ADR-025 W7). The same `EventStreams`
    /// handle is given to data-path producers
    /// (chunk-cluster's `IOStats` sampler, chunk's device-state
    /// observer) so events fan out to every connected admin
    /// client.
    #[must_use]
    pub fn with_event_streams(mut self, streams: crate::event_streams::EventStreams) -> Self {
        self.event_streams = Some(streams);
        self
    }

    /// Builder: attach the global
    /// `kiseki_storage_admin_calls_total{rpc, outcome}` counter so
    /// every RPC bump is visible on `/metrics`. Skip in unit tests.
    #[must_use]
    pub fn with_metrics(mut self, calls_total: Arc<IntCounterVec>) -> Self {
        self.calls_total = Some(calls_total);
        self
    }

    /// Bump `kiseki_storage_admin_calls_total` for `(rpc, outcome)`.
    /// Outcome is one of `ok`, `client_error`, `server_error`,
    /// `unimplemented`. No-op when the counter dep isn't wired (unit tests).
    fn record_outcome(&self, rpc: &'static str, outcome: &'static str) {
        if let Some(c) = self.calls_total.as_ref() {
            c.with_label_values(&[rpc, outcome]).inc();
        }
    }

    /// Map a tonic `Status::code()` to the metric `outcome` label
    /// bucket (matches the Prometheus convention used elsewhere in
    /// the codebase: `client_error` for 4xx-equivalent codes,
    /// `server_error` for 5xx-equivalent, plus the `unimplemented`
    /// special case so W3-W7 stubs are visible on /metrics).
    fn outcome_for(status: &Status) -> &'static str {
        match status.code() {
            Code::Ok => "ok",
            Code::Unimplemented => "unimplemented",
            Code::InvalidArgument
            | Code::NotFound
            | Code::AlreadyExists
            | Code::FailedPrecondition
            | Code::OutOfRange
            | Code::PermissionDenied
            | Code::Unauthenticated
            | Code::ResourceExhausted => "client_error",
            _ => "server_error",
        }
    }

    /// Wrap a handler body so every call emits an OTEL span and
    /// bumps `kiseki_storage_admin_calls_total{rpc, outcome}`.
    /// `rpc` is the fully-qualified span name (e.g.
    /// `"StorageAdminService.ListPools"`); it is also the value of
    /// the metric `rpc` label.
    async fn with_obs<T, F, Fut>(&self, rpc: &'static str, f: F) -> Result<Response<T>, Status>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Response<T>, Status>>,
    {
        let _span = kiseki_tracing::span(rpc);
        let res = f().await;
        let outcome = match &res {
            Ok(_) => "ok",
            Err(s) => Self::outcome_for(s),
        };
        self.record_outcome(rpc, outcome);
        res
    }

    /// `rpc` is the fully-qualified RPC name (e.g.
    /// `"StorageAdminService.GetTuningParams"`) so it matches the
    /// `with_obs` span/metric labels emitted by the implemented
    /// handlers — keeps the `(rpc, outcome)` label cardinality
    /// uniform across implemented and pending RPCs.
    /// Post-W7 every RPC has a real implementation. The helper
    /// stays on the surface for future stubs (`#[allow(dead_code)]`
    /// to keep production clippy clean) and is exercised by the
    /// `metrics_increment_on_unimplemented_outcome_via_unimpl_helper`
    /// test which calls it directly.
    #[allow(dead_code)]
    fn unimpl(&self, rpc: &'static str, workstream: &str, what: &str) -> Status {
        let _span = kiseki_tracing::span(rpc);
        self.record_outcome(rpc, "unimplemented");
        Status::unimplemented(format!("{rpc}: ADR-025 {workstream} — {what}"))
    }

    fn now_iso() -> String {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        // Cheap RFC 3339-ish — chrono would be heavier than the
        // single-line render is worth. Operators get the precision
        // they need from the underlying epoch + their timezone.
        format!("1970-01-01T00:00:00Z+{secs}s")
    }
}

// Map an `AffinityPool` to the wire-level `PoolInfo`. Pure / total
// fn so the per-pool RPCs share the encoding with `ClusterStatus`.
// `overrides` (W5) merges admin-set per-pool thresholds; pass
// `None` for callers that don't have access to the overrides
// store (`ClusterStatus`, BDD harnesses).
fn pool_to_proto_with_overrides(
    pool: &kiseki_chunk::pool::AffinityPool,
    overrides: Option<PoolThresholds>,
) -> pb::PoolInfo {
    let (durability_kind, replication_copies, ec_data_shards, ec_parity_shards) =
        match pool.durability {
            DurabilityStrategy::Replication { copies } => {
                ("replication".to_owned(), u32::from(copies), 0, 0)
            }
            DurabilityStrategy::ErasureCoding {
                data_shards,
                parity_shards,
            } => (
                "erasure_coding".to_owned(),
                0,
                u32::from(data_shards),
                u32::from(parity_shards),
            ),
            // ADR-024 amendment: inline pools surface as their own
            // durability kind. The replicated/EC counts stay 0 — the
            // bytes live in `small/objects` with the per-shard
            // Raft topology providing replication.
            DurabilityStrategy::Inline => ("inline".to_owned(), 0, 0, 0),
        };
    let o = overrides.unwrap_or_default();
    // ADR-024 amendment: surface the size-band tags so admin tooling
    // can show which writes route through which pool.
    let role = match pool.role {
        kiseki_chunk::pool::PoolRole::Chunk => "chunk",
        kiseki_chunk::pool::PoolRole::Metadata => "metadata",
        kiseki_chunk::pool::PoolRole::Inline => "inline",
    }
    .to_owned();
    pb::PoolInfo {
        pool_name: pool.name.clone(),
        durability_kind,
        replication_copies,
        ec_data_shards,
        ec_parity_shards,
        capacity_bytes: pool.capacity_bytes,
        used_bytes: pool.used_bytes,
        device_count: u32::try_from(pool.devices.len()).unwrap_or(u32::MAX),
        // ADR-024 defaults when no override is set; admin override
        // wins via the `overrides` arg.
        warning_threshold_pct: o.warning_pct.filter(|v| *v != 0).unwrap_or(70),
        critical_threshold_pct: o.critical_pct.filter(|v| *v != 0).unwrap_or(85),
        readonly_threshold_pct: o.readonly_pct.filter(|v| *v != 0).unwrap_or(95),
        target_fill_pct: o.target_fill_pct.filter(|v| *v != 0).unwrap_or(70),
        role,
        inline_threshold_bytes: pool.inline_threshold_bytes,
        replication_ceiling_bytes: pool.replication_ceiling_bytes,
        requires_migration: pool.requires_migration,
    }
}

/// Back-compat wrapper for callers that don't have access to a
/// pool-overrides store (cluster-status flat list, BDD harnesses).
fn pool_to_proto(pool: &kiseki_chunk::pool::AffinityPool) -> pb::PoolInfo {
    pool_to_proto_with_overrides(pool, None)
}

fn device_class_to_wire(class: kiseki_chunk::pool::DeviceClass) -> &'static str {
    match class {
        kiseki_chunk::pool::DeviceClass::NvmeSsd => "nvme_ssd",
        kiseki_chunk::pool::DeviceClass::Ssd => "sata_ssd",
        kiseki_chunk::pool::DeviceClass::Hdd => "hdd",
        kiseki_chunk::pool::DeviceClass::Mixed => "mixed",
    }
}

fn device_to_proto(
    pool: &kiseki_chunk::pool::AffinityPool,
    dev: &kiseki_chunk::pool::PoolDevice,
) -> pb::DeviceInfo {
    // Per-device capacity/used isn't tracked separately today —
    // split the pool's totals across the device list as an
    // approximation. ADR-024's per-device tracking is a W5 follow-up.
    let n = pool.devices.len().max(1) as u64;
    pb::DeviceInfo {
        device_id: dev.id.clone(),
        pool_name: pool.name.clone(),
        device_class: device_class_to_wire(pool.device_class).to_owned(),
        capacity_bytes: pool.capacity_bytes / n,
        used_bytes: pool.used_bytes / n,
        online: dev.online,
        evacuating: false, // W5 wires drain orchestrator state
        evacuation_pct: 0,
        sampled_at: StorageAdminGrpc::now_iso(),
    }
}

#[async_trait]
impl StorageAdminService for StorageAdminGrpc {
    type DeviceHealthStream =
        Pin<Box<dyn Stream<Item = Result<pb::DeviceHealthEvent, Status>> + Send>>;
    type IOStatsStream = Pin<Box<dyn Stream<Item = Result<pb::IoStatsEvent, Status>> + Send>>;

    // --- Device management ---

    async fn list_devices(
        &self,
        req: Request<pb::ListDevicesRequest>,
    ) -> Result<Response<pb::ListDevicesResponse>, Status> {
        self.with_obs("StorageAdminService.ListDevices", || async move {
            let store = self.chunk_store.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.ListDevices: chunk_store dep not wired \
                     (call StorageAdminGrpc::with_chunk_store at construction)",
                )
            })?;
            let filter = req.into_inner().pool_name;
            let pools = store.snapshot_pools().await;
            let mut devices = Vec::new();
            for pool in &pools {
                if !filter.is_empty() && pool.name != filter {
                    continue;
                }
                for dev in &pool.devices {
                    devices.push(device_to_proto(pool, dev));
                }
            }
            Ok(Response::new(pb::ListDevicesResponse { devices }))
        })
        .await
    }

    async fn get_device(
        &self,
        req: Request<pb::GetDeviceRequest>,
    ) -> Result<Response<pb::DeviceInfo>, Status> {
        self.with_obs("StorageAdminService.GetDevice", || async move {
            let store = self.chunk_store.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.GetDevice: chunk_store dep not wired",
                )
            })?;
            let id = req.into_inner().device_id;
            if id.is_empty() {
                return Err(Status::invalid_argument("device_id is required"));
            }
            let (pool_name, dev) = store
                .find_device(&id)
                .await
                .ok_or_else(|| Status::not_found(format!("device {id} not found")))?;
            // Need the pool too for per-device fields. snapshot_pools is
            // already a small list; one extra walk is fine.
            let pool = store
                .snapshot_pools()
                .await
                .into_iter()
                .find(|p| p.name == pool_name)
                .ok_or_else(|| {
                    Status::internal(format!(
                        "device {id} found but its pool {pool_name} disappeared",
                    ))
                })?;
            Ok(Response::new(device_to_proto(&pool, &dev)))
        })
        .await
    }

    async fn add_device(
        &self,
        req: Request<pb::AddDeviceRequest>,
    ) -> Result<Response<pb::AddDeviceResponse>, Status> {
        self.with_obs("StorageAdminService.AddDevice", || async move {
            let store = self.chunk_store.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.AddDevice: chunk_store dep not wired",
                )
            })?;
            let admin = caller_identity(&req);
            let r = req.into_inner();
            if r.pool_name.is_empty() {
                return Err(Status::invalid_argument("pool_name is required"));
            }
            if r.device_id.is_empty() {
                return Err(Status::invalid_argument("device_id is required"));
            }
            let description = audit_text![
                "device ",
                Named(&r.device_id),
                ": -> Healthy (added to pool ",
                Named(&r.pool_name),
                ")"
            ];
            let device = PoolDevice {
                id: r.device_id,
                online: true,
            };
            self.audit_device_transition(&admin, description, async {
                store
                    .add_device_to_pool(&r.pool_name, device)
                    .await
                    .map_err(|e| {
                        if e.contains("not found") {
                            Status::not_found(e)
                        } else if e.contains("already") {
                            Status::already_exists(e)
                        } else {
                            Status::internal(e)
                        }
                    })
            })
            .await?;
            Ok(Response::new(pb::AddDeviceResponse {
                committed_at_log_index: 0,
            }))
        })
        .await
    }

    async fn remove_device(
        &self,
        req: Request<pb::RemoveDeviceRequest>,
    ) -> Result<Response<pb::RemoveDeviceResponse>, Status> {
        self.with_obs("StorageAdminService.RemoveDevice", || async move {
            let store = self.chunk_store.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.RemoveDevice: chunk_store dep not wired",
                )
            })?;
            let admin = caller_identity(&req);
            let id = req.into_inner().device_id;
            if id.is_empty() {
                return Err(Status::invalid_argument("device_id is required"));
            }
            self.audit_device_transition(
                &admin,
                audit_text!["device ", Named(&id), ": -> Removed"],
                async {
                    store.remove_device(&id).await.map_err(|e| {
                        if e.contains("not found") {
                            Status::not_found(e)
                        } else {
                            Status::internal(e)
                        }
                    })
                },
            )
            .await?;
            Ok(Response::new(pb::RemoveDeviceResponse {
                committed_at_log_index: 0,
            }))
        })
        .await
    }

    async fn evacuate_device(
        &self,
        req: Request<pb::EvacuateDeviceRequest>,
    ) -> Result<Response<pb::EvacuateDeviceResponse>, Status> {
        self.with_obs("StorageAdminService.EvacuateDevice", || async move {
            let store = self.chunk_store.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.EvacuateDevice: chunk_store dep not wired",
                )
            })?;
            let registry = self.evacuations.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.EvacuateDevice: evacuation registry dep not wired",
                )
            })?;
            let r = req.into_inner();
            if r.device_id.is_empty() {
                return Err(Status::invalid_argument("device_id is required"));
            }
            // Confirm the device exists before registering an
            // evacuation entry — otherwise CancelEvacuation has
            // a dangling id with no worker to cancel.
            let _ = store
                .find_device(&r.device_id)
                .await
                .ok_or_else(|| Status::not_found(format!("device {} not found", r.device_id)))?;
            // Stable evac id; the drain orchestrator (ADR-035 +
            // future Raft delta) will be the producer of the
            // actual progress updates.
            let evacuation_id = uuid::Uuid::new_v4().to_string();
            // Stub progress: 16-byte device id (we synthesize
            // since the API uses a string id; pad/truncate via
            // a hash so cancel correlation works without coupling
            // to a specific id format).
            let mut dev_bytes = [0u8; 16];
            for (i, b) in r.device_id.as_bytes().iter().take(16).enumerate() {
                dev_bytes[i] = *b;
            }
            let progress = Arc::new(EvacuationProgress::new(dev_bytes, 0));
            registry.register(evacuation_id.clone(), progress);
            Ok(Response::new(pb::EvacuateDeviceResponse {
                evacuation_id,
                committed_at_log_index: 0,
            }))
        })
        .await
    }

    async fn cancel_evacuation(
        &self,
        req: Request<pb::CancelEvacuationRequest>,
    ) -> Result<Response<pb::CancelEvacuationResponse>, Status> {
        self.with_obs("StorageAdminService.CancelEvacuation", || async move {
            let registry = self.evacuations.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.CancelEvacuation: evacuation registry dep not wired",
                )
            })?;
            let id = req.into_inner().evacuation_id;
            if id.is_empty() {
                return Err(Status::invalid_argument("evacuation_id is required"));
            }
            if !registry.cancel(&id) {
                return Err(Status::not_found(format!("evacuation {id} not found")));
            }
            // committed_at_log_index = 0 — node-local mutation;
            // W5 will replicate the cancellation via Raft if it
            // turns out cluster-wide visibility is needed.
            Ok(Response::new(pb::CancelEvacuationResponse {
                committed_at_log_index: 0,
            }))
        })
        .await
    }

    // --- Pool management ---

    async fn list_pools(
        &self,
        _req: Request<pb::ListPoolsRequest>,
    ) -> Result<Response<pb::ListPoolsResponse>, Status> {
        self.with_obs("StorageAdminService.ListPools", || async move {
            let store = self.chunk_store.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.ListPools: chunk_store dep not wired",
                )
            })?;
            let pools = store
                .snapshot_pools()
                .await
                .iter()
                .map(pool_to_proto)
                .collect();
            Ok(Response::new(pb::ListPoolsResponse { pools }))
        })
        .await
    }

    async fn get_pool(
        &self,
        req: Request<pb::GetPoolRequest>,
    ) -> Result<Response<pb::PoolInfo>, Status> {
        self.with_obs("StorageAdminService.GetPool", || async move {
            let store = self.chunk_store.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.GetPool: chunk_store dep not wired",
                )
            })?;
            let name = req.into_inner().pool_name;
            if name.is_empty() {
                return Err(Status::invalid_argument("pool_name is required"));
            }
            let pool = store
                .snapshot_pools()
                .await
                .into_iter()
                .find(|p| p.name == name)
                .ok_or_else(|| Status::not_found(format!("pool {name} not found")))?;
            // Merge ADR-025 W5 admin-set per-pool thresholds.
            let overrides = self
                .pool_mutations
                .as_ref()
                .and_then(|d| d.thresholds.get(&name));
            Ok(Response::new(pool_to_proto_with_overrides(
                &pool, overrides,
            )))
        })
        .await
    }

    async fn create_pool(
        &self,
        req: Request<pb::CreatePoolRequest>,
    ) -> Result<Response<pb::CreatePoolResponse>, Status> {
        self.with_obs("StorageAdminService.CreatePool", || async move {
            let store = self.chunk_store.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.CreatePool: chunk_store dep not wired",
                )
            })?;
            let admin = caller_identity(&req);
            let r = req.into_inner();
            let pool_name = r.pool_name.clone();
            if r.pool_name.is_empty() {
                return Err(Status::invalid_argument("pool_name is required"));
            }
            if r.pool_name == kiseki_chunk::AUDIT_SEGMENTS {
                return Err(Status::invalid_argument(
                    "pool_name is the one of the audit log's segments",
                ));
            }
            let device_class = parse_device_class(&r.device_class)?;
            let durability = parse_durability(
                &r.durability_kind,
                r.replication_copies,
                r.ec_data_shards,
                r.ec_parity_shards,
            )?;
            // ADR-024 amendment §"three-tier durability by size band"
            // optional fields. Empty / zero → server default.
            let role = parse_pool_role(&r.role)?;
            let inline_threshold_bytes = if r.inline_threshold_bytes == 0 {
                kiseki_chunk::pool::DEFAULT_INLINE_THRESHOLD_BYTES
            } else {
                r.inline_threshold_bytes
            };
            let replication_ceiling_bytes = if r.replication_ceiling_bytes == 0 {
                kiseki_chunk::pool::DEFAULT_REPLICATION_CEILING_BYTES
            } else {
                r.replication_ceiling_bytes
            };
            let pool = AffinityPool {
                name: r.pool_name.clone(),
                durability,
                device_class,
                capacity_bytes: r.initial_capacity_bytes,
                used_bytes: 0,
                devices: Vec::new(),
                role,
                inline_threshold_bytes,
                replication_ceiling_bytes,
                requires_migration: r.requires_migration,
            };
            self.audit_pool_modification(
                &admin,
                audit_text!["CreatePool ", Named(&pool_name)],
                async {
                    store.add_pool(pool).await.map_err(|e| {
                        if e.contains("already exists") {
                            Status::already_exists(e)
                        } else {
                            Status::internal(e)
                        }
                    })
                },
                |()| AuditText::default(),
            )
            .await?;
            Ok(Response::new(pb::CreatePoolResponse {
                committed_at_log_index: 0,
            }))
        })
        .await
    }

    async fn set_pool_durability(
        &self,
        req: Request<pb::SetPoolDurabilityRequest>,
    ) -> Result<Response<pb::SetPoolDurabilityResponse>, Status> {
        self.with_obs("StorageAdminService.SetPoolDurability", || async move {
            let store = self.chunk_store.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.SetPoolDurability: chunk_store dep not wired",
                )
            })?;
            let admin = caller_identity(&req);
            let r = req.into_inner();
            if r.pool_name.is_empty() {
                return Err(Status::invalid_argument("pool_name is required"));
            }
            let strategy = parse_durability(
                &r.durability_kind,
                r.replication_copies,
                r.ec_data_shards,
                r.ec_parity_shards,
            )?;
            self.audit_pool_modification(
                &admin,
                audit_text![
                    "SetPoolDurability ",
                    Named(&r.pool_name),
                    ": ",
                    Named(&format!("{strategy:?}"))
                ],
                async {
                    store
                        .set_pool_durability(&r.pool_name, strategy)
                        .await
                        .map_err(|e| {
                            if e.contains("not found") {
                                Status::not_found(e)
                            } else if e.contains("non-empty") {
                                Status::failed_precondition(e)
                            } else {
                                Status::internal(e)
                            }
                        })
                },
                |()| AuditText::default(),
            )
            .await?;
            Ok(Response::new(pb::SetPoolDurabilityResponse {
                committed_at_log_index: 0,
            }))
        })
        .await
    }

    async fn set_pool_thresholds(
        &self,
        req: Request<pb::SetPoolThresholdsRequest>,
    ) -> Result<Response<pb::SetPoolThresholdsResponse>, Status> {
        self.with_obs("StorageAdminService.SetPoolThresholds", || async move {
            let deps = self.pool_mutations.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.SetPoolThresholds: pool_mutations dep not wired",
                )
            })?;
            let store = self.chunk_store.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.SetPoolThresholds: chunk_store dep not wired",
                )
            })?;
            let admin = caller_identity(&req);
            let r = req.into_inner();
            if r.pool_name.is_empty() {
                return Err(Status::invalid_argument("pool_name is required"));
            }
            // Confirm the pool exists before storing overrides —
            // operators expect an explicit NotFound rather than
            // silently creating a record for a missing pool.
            if store
                .snapshot_pools()
                .await
                .iter()
                .all(|p| p.name != r.pool_name)
            {
                return Err(Status::not_found(format!("pool {} not found", r.pool_name)));
            }
            let thresholds = PoolThresholds {
                warning_pct: Some(r.warning_threshold_pct),
                critical_pct: Some(r.critical_threshold_pct),
                readonly_pct: Some(r.readonly_threshold_pct),
                target_fill_pct: Some(r.target_fill_pct),
            };
            self.audit_pool_modification(
                &admin,
                audit_text![
                    "SetPoolThresholds ",
                    Named(&r.pool_name),
                    ": warning ",
                    r.warning_threshold_pct,
                    "% critical ",
                    r.critical_threshold_pct,
                    "% readonly ",
                    r.readonly_threshold_pct,
                    "% target ",
                    r.target_fill_pct,
                    "%"
                ],
                async {
                    deps.thresholds
                        .set(&r.pool_name, thresholds)
                        .map_err(Status::invalid_argument)
                },
                |()| AuditText::default(),
            )
            .await?;
            Ok(Response::new(pb::SetPoolThresholdsResponse {
                committed_at_log_index: 0,
            }))
        })
        .await
    }

    async fn rebalance_pool(
        &self,
        req: Request<pb::RebalancePoolRequest>,
    ) -> Result<Response<pb::RebalancePoolResponse>, Status> {
        self.with_obs("StorageAdminService.RebalancePool", || async move {
            let deps = self.pool_mutations.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.RebalancePool: pool_mutations dep not wired",
                )
            })?;
            let store = self.chunk_store.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.RebalancePool: chunk_store dep not wired",
                )
            })?;
            let admin = caller_identity(&req);
            let r = req.into_inner();
            if r.pool_name.is_empty() {
                return Err(Status::invalid_argument("pool_name is required"));
            }
            if store
                .snapshot_pools()
                .await
                .iter()
                .all(|p| p.name != r.pool_name)
            {
                return Err(Status::not_found(format!("pool {} not found", r.pool_name)));
            }
            // Real rebalance worker isn't implemented in this
            // crate; the tracker hands back a stable id so
            // operators can correlate logs and a future
            // ListRebalances RPC has a backing store.
            let description = audit_text![
                "RebalancePool ",
                Named(&r.pool_name),
                " at ",
                r.throughput_mb_s,
                " MB/s"
            ];
            let rebalance_id = self
                .audit_pool_modification(
                    &admin,
                    description,
                    async { Ok(deps.rebalance.record(r.pool_name, r.throughput_mb_s)) },
                    |id| audit_text!["id ", Named(id)],
                )
                .await?;
            Ok(Response::new(pb::RebalancePoolResponse { rebalance_id }))
        })
        .await
    }

    // --- Performance tuning ---

    async fn get_tuning_params(
        &self,
        _req: Request<pb::GetTuningParamsRequest>,
    ) -> Result<Response<pb::TuningParams>, Status> {
        self.with_obs("StorageAdminService.GetTuningParams", || async move {
            let tuning = self.tuning.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.GetTuningParams: tuning store dep not wired",
                )
            })?;
            Ok(Response::new(tuning.get().await.to_proto()))
        })
        .await
    }

    async fn set_tuning_params(
        &self,
        req: Request<pb::SetTuningParamsRequest>,
    ) -> Result<Response<pb::SetTuningParamsResponse>, Status> {
        self.with_obs("StorageAdminService.SetTuningParams", || async move {
            let tuning = self.tuning.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.SetTuningParams: tuning store dep not wired",
                )
            })?;
            let admin = caller_identity(&req);
            let pb_params = req
                .into_inner()
                .params
                .ok_or_else(|| Status::invalid_argument("params is required"))?;
            let params = crate::tuning::TuningParams::from_proto(&pb_params);
            // `set` runs validate() first; bounds errors map to
            // InvalidArgument naming the offending field.
            params.validate()?;
            // I-A6: one audit record per changed parameter (ADR-057 §2),
            // committed before the change (route (a), D29d(d)).
            let change = |name: &'static str, before: u32, after: u32| {
                audit_text!["SetTuningParams ", name, ": ", before, " -> ", after]
            };
            let planned: Vec<AuditText> = tuning
                .get()
                .await
                .changes_to(&params)
                .into_iter()
                .map(|(name, before, after)| change(name, before, after))
                .collect();
            if let Some(audit) = self.audit.as_ref() {
                for line in &planned {
                    audit
                        .append_committed(self.admin_record(
                            &admin,
                            None,
                            audit_text![line, ": requested"],
                        ))
                        .await
                        .map_err(|e| {
                            Status::unavailable(format!(
                                "audit log: {e}; SetTuningParams not attempted"
                            ))
                        })?;
                }
            }
            let result = tuning.set(params).await;
            if let Some(audit) = self.audit.as_ref() {
                // The applied lines come from the value `set` replaced, so a
                // concurrent change between `get` and `set` shows here.
                let outcomes: Vec<AuditText> = match &result {
                    Ok(old) => old
                        .changes_to(&params)
                        .into_iter()
                        .map(|(name, before, after)| {
                            audit_text![change(name, before, after), ": applied"]
                        })
                        .collect(),
                    Err(status) => planned
                        .iter()
                        .map(|line| audit_text![line, ": refused: ", Reported(status.message())])
                        .collect(),
                };
                for line in outcomes {
                    if let Err(e) = audit
                        .append_committed(self.admin_record(&admin, None, line))
                        .await
                    {
                        tracing::warn!(error = %e, "audit: tuning outcome record failed");
                    }
                }
            }
            result?;
            // Raft replication lands in W5 — until then the
            // committed_at_log_index is best-effort 0 (single-node
            // local apply). Documented in ADR-025 W3 plan.
            Ok(Response::new(pb::SetTuningParamsResponse {
                committed_at_log_index: 0,
            }))
        })
        .await
    }

    // --- Cluster observability ---

    async fn cluster_status(
        &self,
        _req: Request<pb::ClusterStatusRequest>,
    ) -> Result<Response<pb::AdminClusterStatus>, Status> {
        self.with_obs("StorageAdminService.ClusterStatus", || async move {
            let store = self.chunk_store.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.ClusterStatus: chunk_store dep not wired",
                )
            })?;
            let pools = store.snapshot_pools().await;
            let total: u64 = pools.iter().map(|p| p.capacity_bytes).sum();
            let used: u64 = pools.iter().map(|p| p.used_bytes).sum();
            let node_count = if self.cluster_nodes.is_empty() {
                1
            } else {
                self.cluster_nodes.len()
            };
            // No raft-membership query wired yet (W5 territory). Best-
            // effort: report this node as the leader. Operators on a
            // multi-node cluster should treat this as an upper bound
            // until W5 plumbs the real query.
            let leader_node = if self.self_node_id == 0 {
                String::new()
            } else {
                format!("node-{}", self.self_node_id)
            };
            Ok(Response::new(pb::AdminClusterStatus {
                node_count: u32::try_from(node_count).unwrap_or(u32::MAX),
                shard_count: 1, // single-shard today; W5's SplitShard makes this dynamic
                pool_count: u32::try_from(pools.len()).unwrap_or(u32::MAX),
                total_capacity_bytes: total,
                used_capacity_bytes: used,
                maintenance_mode: false, // W4 wires SetShardMaintenance backing flag
                leader_node,
                sampled_at: Self::now_iso(),
            }))
        })
        .await
    }

    async fn pool_status(
        &self,
        req: Request<pb::PoolStatusRequest>,
    ) -> Result<Response<pb::AdminPoolStatus>, Status> {
        // Without per-pool overrides (W5), use ADR-024 defaults to
        // compute capacity_state.
        const WARN: u64 = 70;
        const CRIT: u64 = 85;
        const RO: u64 = 95;

        self.with_obs("StorageAdminService.PoolStatus", || async move {
            let store = self.chunk_store.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.PoolStatus: chunk_store dep not wired",
                )
            })?;
            let name = req.into_inner().pool_name;
            if name.is_empty() {
                return Err(Status::invalid_argument("pool_name is required"));
            }
            let pool = store
                .snapshot_pools()
                .await
                .into_iter()
                .find(|p| p.name == name)
                .ok_or_else(|| Status::not_found(format!("pool {name} not found")))?;
            let overrides = self
                .pool_mutations
                .as_ref()
                .and_then(|d| d.thresholds.get(&name));
            let pool_proto = pool_to_proto_with_overrides(&pool, overrides);
            let devices = pool
                .devices
                .iter()
                .map(|d| device_to_proto(&pool, d))
                .collect();
            let fill_pct = pool
                .used_bytes
                .saturating_mul(100)
                .checked_div(pool.capacity_bytes)
                .unwrap_or(0);
            let capacity_state = if fill_pct >= RO {
                "readonly"
            } else if fill_pct >= CRIT {
                "critical"
            } else if fill_pct >= WARN {
                "warning"
            } else {
                "ok"
            };
            Ok(Response::new(pb::AdminPoolStatus {
                pool: Some(pool_proto),
                devices,
                capacity_state: capacity_state.to_owned(),
                // Per-pool chunk count + fragment count requires a
                // chunk-store query that doesn't exist yet (the underlying
                // ChunkStore tracks one global chunk map, not per-pool).
                // W5's CreatePool will land per-pool indexes; for now
                // these are 0 and operators rely on `chunk_count()` from
                // the existing /metrics endpoint instead.
                chunk_count: 0,
                fragments_total: 0,
            }))
        })
        .await
    }

    async fn device_health(
        &self,
        req: Request<pb::DeviceHealthRequest>,
    ) -> Result<Response<Self::DeviceHealthStream>, Status> {
        const RPC: &str = "StorageAdminService.DeviceHealth";
        let _span = kiseki_tracing::span(RPC);
        let Some(streams) = self.event_streams.as_ref() else {
            self.record_outcome(RPC, "client_error");
            return Err(Status::failed_precondition(
                "StorageAdminService.DeviceHealth: event_streams dep not wired",
            ));
        };
        let device_filter = req.into_inner().device_id;
        let rx = streams.device_health.subscribe();
        let stream = broadcast_to_stream_filtered(rx, move |ev: &pb::DeviceHealthEvent| {
            device_filter.is_empty() || ev.device_id == device_filter
        });
        self.record_outcome(RPC, "ok");
        Ok(Response::new(Box::pin(stream)))
    }

    async fn io_stats(
        &self,
        _req: Request<pb::IoStatsRequest>,
    ) -> Result<Response<Self::IOStatsStream>, Status> {
        const RPC: &str = "StorageAdminService.IOStats";
        let _span = kiseki_tracing::span(RPC);
        let Some(streams) = self.event_streams.as_ref() else {
            self.record_outcome(RPC, "client_error");
            return Err(Status::failed_precondition(
                "StorageAdminService.IOStats: event_streams dep not wired",
            ));
        };
        let rx = streams.io_stats.subscribe();
        let stream = broadcast_to_stream_filtered(rx, |_: &pb::IoStatsEvent| true);
        self.record_outcome(RPC, "ok");
        Ok(Response::new(Box::pin(stream)))
    }

    // --- Shard management ---

    async fn list_shards(
        &self,
        req: Request<pb::ListShardsRequest>,
    ) -> Result<Response<pb::ListShardsResponse>, Status> {
        self.with_obs("StorageAdminService.ListShards", || async move {
            let filter = req.into_inner().tenant_id;
            // Enumerate what the store actually holds. Before this, the
            // handler returned the bootstrap shard and nothing else —
            // "Single-shard cluster today" — so a shard created by the
            // `SplitShard` RPC on this very service was invisible to
            // every admin client. `SplitShard` shipped without its
            // enumeration half.
            if let (Some(raft), Some(log)) = (self.raft_store.as_ref(), self.log_store.as_ref()) {
                let mut shards = Vec::new();
                for id in raft.shard_ids() {
                    // A shard that disappears between the id snapshot and
                    // the read (split, merge, eviction) is skipped, not
                    // fatal — enumeration is a best-effort snapshot.
                    let Ok(info) = log.shard_health(id).await else {
                        continue;
                    };
                    if filter.is_empty() || filter == info.tenant_id.0.to_string() {
                        shards.push(Self::admin_shard_info_from(&info));
                    }
                }
                // Stable order so a client diffing successive calls sees
                // real changes rather than map iteration order.
                shards.sort_by(|a, b| a.shard_id.cmp(&b.shard_id));
                return Ok(Response::new(pb::ListShardsResponse { shards }));
            }
            // No shard-store handle (unit fixtures, single-node runtimes
            // predating the wiring): fall back to the bootstrap shard.
            if filter.is_empty() || filter == Self::bootstrap_tenant_string() {
                Ok(Response::new(pb::ListShardsResponse {
                    shards: vec![self.bootstrap_admin_shard_info()],
                }))
            } else {
                Ok(Response::new(pb::ListShardsResponse { shards: Vec::new() }))
            }
        })
        .await
    }

    async fn get_shard(
        &self,
        req: Request<pb::GetShardRequest>,
    ) -> Result<Response<pb::AdminShardInfo>, Status> {
        self.with_obs("StorageAdminService.GetShard", || async move {
            let id = req.into_inner().shard_id;
            if id.is_empty() {
                return Err(Status::invalid_argument("shard_id is required"));
            }
            // Read the shard the caller asked for. Before this, any id
            // other than the bootstrap shard's returned NOT_FOUND, so a
            // shard produced by `SplitShard` could not be inspected at
            // all — and the fields that were returned for the bootstrap
            // shard (`last_applied_log_index`, `entry_count`) were
            // hardcoded zero rather than read.
            if let Some(log) = self.log_store.as_ref() {
                let shard = parse_shard_id(&id)?;
                return match log.shard_health(shard).await {
                    Ok(info) => Ok(Response::new(Self::admin_shard_info_from(&info))),
                    Err(kiseki_log::error::LogError::ShardNotFound(_)) => {
                        Err(Status::not_found(format!("shard {id} not found")))
                    }
                    Err(e) => Err(Status::internal(format!("get_shard: {e}"))),
                };
            }
            let info = self.bootstrap_admin_shard_info();
            if info.shard_id != id {
                return Err(Status::not_found(format!("shard {id} not found")));
            }
            Ok(Response::new(info))
        })
        .await
    }

    #[tracing::instrument(skip(self, req), fields(shard_id = %req.get_ref().shard_id, self_node_id = self.self_node_id))]
    async fn split_shard(
        &self,
        req: Request<pb::SplitShardRequest>,
    ) -> Result<Response<pb::SplitShardResponse>, Status> {
        self.with_obs("StorageAdminService.SplitShard", || async move {
            // ADR-033 §4 + split escalation (2026-12-15, option 1): a
            // split writes the source shard's Raft group and the new
            // shard's, so it runs on the source shard's leader. What it
            // writes to the control plane, `submit_control` forwards.
            if let Some(forwarded) = self.forward_split_to_source_leader(&req).await? {
                return Ok(forwarded);
            }
            let log = self.log_store.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.SplitShard: log_store dep not wired",
                )
            })?;
            let admin = caller_identity(&req);
            let r = req.into_inner();
            if r.shard_id.is_empty() {
                return Err(Status::invalid_argument("shard_id is required"));
            }
            let shard = parse_shard_id(&r.shard_id)?;
            let new_shard = ShardId(uuid::Uuid::new_v4());
            let source = |e| {
                if matches!(e, kiseki_log::error::LogError::ShardNotFound(_)) {
                    Status::not_found(format!("shard {} not found", r.shard_id))
                } else {
                    Status::internal(format!("split: read source: {e}"))
                }
            };
            // The shard's tenant, whose trail the split belongs in.
            let tenant = log.shard_health(shard).await.map_err(source)?.tenant_id;
            // I-A7 (shard topology changes), route (a), owner decision
            // 2026-12-21 (R1 rev 4): the request is committed before
            // `PrepareSplit` reserves the split, and the outcome after. A split
            // the audit log cannot record is not attempted.
            self.audited(
                &admin,
                Some(tenant),
                // The new shard is named up front: a failure after
                // `PrepareSplit` commits is recorded as refused, and the trail
                // must still identify the shard that now exists in topology.
                audit_text!["SplitShard ", shard, " into ", new_shard],
                async {
                    if let Some(control) = self.cluster_control.as_ref() {
                        return self.split_in_cluster(control, shard, new_shard).await;
                    }
                    // Without a control plane there is one node, and the
                    // legacy `LogOps::split_shard` is self-contained.
                    let source_info = log.shard_health(shard).await.map_err(source)?;
                    let midpoint = kiseki_log::auto_split::compute_midpoint(
                        &source_info.range_start,
                        &source_info.range_end,
                    );
                    if midpoint.is_none() {
                        return Err(Status::failed_precondition(
                            kiseki_log::error::LogError::ShardRangeIndivisible(shard).to_string(),
                        ));
                    }

                    // P3a (GH #223): this split replays the log from sequence 1,
                    // and a pruned one would silently lose keys.
                    let boundary = log.gc_boundary(shard).await.map_or(0, |b| b.0);
                    if boundary > 1 {
                        return Err(Status::failed_precondition(
                            kiseki_log::error::LogError::DeltaLogPruned {
                                shard_id: shard,
                                gc_boundary: boundary,
                            }
                            .to_string(),
                        ));
                    }

                    Self::refuse_data(log.as_ref(), shard, source_info.tip.0).await?;

                    // Retry while the shard has no leader. The 15 s mirror
                    // `submit_control`.
                    let split_deadline =
                        std::time::Instant::now() + std::time::Duration::from_secs(15);
                    let mut split_attempt = 0u32;
                    loop {
                        match log.split_shard(
                            shard,
                            new_shard,
                            kiseki_common::ids::NodeId(self.self_node_id.max(1)),
                        ) {
                            Ok(_) => break,
                            Err(kiseki_log::error::LogError::ShardNotFound(_)) => {
                                return Err(Status::not_found(format!(
                                    "shard {} not found",
                                    r.shard_id
                                )));
                            }
                            // P3a (GH #223): typed refusal — surface as
                            // FAILED_PRECONDITION (matches `kiseki_log::grpc::
                            // to_status`), not an opaque INTERNAL. Reached
                            // only when the boundary advanced between the
                            // fail-fast gate above and this step.
                            Err(e @ kiseki_log::error::LogError::DeltaLogPruned { .. }) => {
                                return Err(Status::failed_precondition(format!("split: {e}")));
                            }
                            Err(e)
                                if matches!(
                                    e,
                                    kiseki_log::error::LogError::LeaderUnavailable(_)
                                        | kiseki_log::error::LogError::ForwardToLeader { .. }
                                        | kiseki_log::error::LogError::ShardSplitting(_)
                                ) && std::time::Instant::now() < split_deadline =>
                            {
                                split_attempt += 1;
                                tracing::debug!(
                                    attempt = split_attempt,
                                    error = %e,
                                    "SplitShard: source rebalance retry on transient leader state",
                                );
                                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                            }
                            Err(e) => {
                                return Err(Status::internal(format!(
                                    "split: source rebalance: {e}"
                                )));
                            }
                        }
                    }

                    Ok(Response::new(pb::SplitShardResponse {
                        left_shard_id: shard.0.to_string(),
                        right_shard_id: new_shard.0.to_string(),
                        committed_at_log_index: 0,
                    }))
                },
                |_: &Response<pb::SplitShardResponse>| AuditText::default(),
            )
            .await
        })
        .await
    }

    #[tracing::instrument(skip(self, req), fields(left = %req.get_ref().left_shard_id, right = %req.get_ref().right_shard_id, self_node_id = self.self_node_id))]
    async fn merge_shards(
        &self,
        req: Request<pb::MergeShardsRequest>,
    ) -> Result<Response<pb::MergeShardsResponse>, Status> {
        self.with_obs("StorageAdminService.MergeShards", || async move {
            use crate::cluster_control::state_machine::ShardOwner;
            let r = req.get_ref();
            if r.left_shard_id.is_empty() || r.right_shard_id.is_empty() {
                return Err(Status::invalid_argument(
                    "left_shard_id and right_shard_id are required",
                ));
            }
            let left = parse_shard_id(&r.left_shard_id)?;
            let right = parse_shard_id(&r.right_shard_id)?;
            if left == right {
                return Err(Status::invalid_argument(
                    "left and right shards must differ",
                ));
            }
            let admin = caller_identity(&req);
            let control = self.cluster_control.as_ref().ok_or_else(|| {
                Status::failed_precondition("MergeShards: no control plane on this node")
            })?;
            // An older map could still have the ranges before the last split.
            let current = control.catch_up(MAP_SEEN_WITHIN).await;
            current.map_err(|e| Status::unavailable(format!("MergeShards: {e}")))?;
            let state = control.state();
            // The shard below gives its part to the one above, however the
            // caller names them (ADR-034 §2a).
            let (lower, upper) = if state.is_above(left, right).await {
                (right, left)
            } else {
                (left, right)
            };
            let tenant = match state.split_owner(lower).await {
                ShardOwner::Mapped(ns) => state.namespace_tenant(&ns).await,
                _ => return Err(Status::not_found(format!("shard {} is in no map", lower.0))),
            };
            // I-A7: the request before the merge is reserved, the outcome by
            // the split driver.
            self.audited(
                &admin,
                tenant,
                audit_text!["MergeShards ", lower, " into ", upper],
                self.merge_in_cluster(control, lower, upper),
                |_: &Response<pb::MergeShardsResponse>| AuditText::default(),
            )
            .await
        })
        .await
    }

    async fn submit_control_command(
        &self,
        req: Request<pb::SubmitControlCommandRequest>,
    ) -> Result<Response<pb::SubmitControlCommandResponse>, Status> {
        use crate::cluster_control::ControlCommand;
        use kiseki_control::retention::DurableHoldScope;
        self.with_obs("StorageAdminService.SubmitControlCommand", || async move {
            let fabric_id = fabric_caller(&req, SUBMIT_CONTROL_COMMAND)?;
            let cmd: ControlCommand =
                serde_json::from_slice(&req.get_ref().command_json).map_err(|e| {
                    Status::invalid_argument(format!("SubmitControlCommand: bad command: {e}"))
                })?;
            // Only what a forwarding path sends (architect verdict
            // 2026-12-21): every other command is proposed locally by the
            // node that decides it, so over this RPC it could only be a
            // bypass.
            if !forwardable(&cmd) {
                return Err(Status::permission_denied(format!(
                    "SubmitControlCommand: {cmd} is not forwarded; it is proposed only \
                     by the node that decides it"
                )));
            }
            // A node of an older version does not refuse it itself (ADR-009 §4).
            if let ControlCommand::SetRetentionHold { record, .. } = &cmd {
                if DurableHoldScope::from(record.scope.clone()).is_the_clusters_own() {
                    return Err(Status::invalid_argument(
                        "SubmitControlCommand: no retention hold covers the audit log's own",
                    ));
                }
            }
            // Admission before the control-plane lookup, so a refused caller
            // learns nothing about this node. Without a control plane there
            // are no voters, and a certificate binds to none.
            let voters = self
                .cluster_control
                .as_ref()
                .map(|c| c.voters())
                .unwrap_or_default();
            admit_control_forward(
                fabric_id.as_deref(),
                self.production,
                &voters,
                self.self_node_id,
                &cmd,
            )?;
            let ctrl = self.cluster_control.as_ref().ok_or_else(|| {
                Status::failed_precondition("SubmitControlCommand: no control plane on this node")
            })?;
            if ctrl.raft().current_leader().await != Some(self.self_node_id) {
                return Err(Status::unavailable(
                    "SubmitControlCommand: this node is not the control-plane leader",
                ));
            }
            first_touch_shape(&ctrl.state(), &voters, &cmd).await?;
            self.is_decided(ctrl, &cmd).await?;
            let cmd = cmd
                .stamped_by_leader(kiseki_control::iam::wall_clock_ms())
                .map_err(|e| Status::failed_precondition(format!("SubmitControlCommand: {e}")))?;
            self.record_relay(&ctrl.state(), fabric_id.as_deref(), &cmd)
                .await?;
            let submitted = if req.get_ref().wait_for_voters {
                ctrl.submit_and_wait_for_voters(cmd, CONTROL_VOTER_WAIT)
                    .await
            } else {
                ctrl.submit(cmd).await
            };
            let response =
                submitted.map_err(|e| Status::unavailable(format!("SubmitControlCommand: {e}")))?;
            refused_by_control_plane("SubmitControlCommand", &response)?;
            Ok(Response::new(pb::SubmitControlCommandResponse {}))
        })
        .await
    }

    async fn refresh_provider_keys(
        &self,
        req: Request<pb::RefreshProviderKeysRequest>,
    ) -> Result<Response<pb::RefreshProviderKeysResponse>, Status> {
        self.with_obs("StorageAdminService.RefreshProviderKeys", || async move {
            let fabric_id = fabric_caller(&req, REFRESH_PROVIDER_KEYS)?;
            let voters = self.cluster_control.as_ref().map(|c| c.voters());
            admit_node(
                REFRESH_PROVIDER_KEYS,
                fabric_id.as_deref(),
                self.production,
                &voters.unwrap_or_default(),
                self.self_node_id,
            )?;
            let tenant = uuid::Uuid::parse_str(&req.get_ref().tenant_id);
            let tenant = tenant.map_err(|_| Status::invalid_argument("tenant_id is no UUID"))?;
            let keys = self.provider_keys.as_ref().ok_or_else(|| {
                Status::unimplemented("this node may not fetch anybody's signing keys")
            })?;
            keys.refresh(kiseki_common::ids::OrgId(tenant)).await?;
            Ok(Response::new(pb::RefreshProviderKeysResponse {}))
        })
        .await
    }

    async fn change_policy_for(
        &self,
        req: Request<pb::ChangePolicyForRequest>,
    ) -> Result<Response<pb::ChangePolicyForResponse>, Status> {
        self.with_obs("StorageAdminService.ChangePolicyFor", || async move {
            let fabric_id = fabric_caller(&req, CHANGE_POLICY_FOR)?;
            let voters = self.cluster_control.as_ref().map(|c| c.voters());
            let from = admit_node(
                CHANGE_POLICY_FOR,
                fabric_id.as_deref(),
                self.production,
                &voters.unwrap_or_default(),
                self.self_node_id,
            )?;
            let policies = self.policies.as_ref().ok_or_else(|| {
                Status::unimplemented("a server without a control plane keeps no policy")
            })?;
            let mut answer = pb::ChangePolicyForResponse::default();
            answer.set_outcome(policies.asked(from, req.into_inner()).await?);
            Ok(Response::new(answer))
        })
        .await
    }

    async fn propose_forced_removal(
        &self,
        req: Request<pb::ProposeForcedRemovalRequest>,
    ) -> Result<Response<pb::ForcedRemovalInfo>, Status> {
        self.with_obs("StorageAdminService.ProposeForcedRemoval", || async move {
            let who = person(&req, "ProposeForcedRemoval")?;
            let made = self.forced()?.admin.propose(who, req.into_inner()).await?;
            Ok(Response::new(made))
        })
        .await
    }

    async fn answer_forced_removal(
        &self,
        req: Request<pb::AnswerForcedRemovalRequest>,
    ) -> Result<Response<pb::AnswerForcedRemovalResponse>, Status> {
        self.with_obs("StorageAdminService.AnswerForcedRemoval", || async move {
            let who = person(&req, "AnswerForcedRemoval")?;
            self.forced()?.admin.answer(who, req.into_inner()).await?;
            Ok(Response::new(pb::AnswerForcedRemovalResponse {}))
        })
        .await
    }

    async fn list_forced_removals(
        &self,
        _req: Request<pb::ListForcedRemovalsRequest>,
    ) -> Result<Response<pb::ListForcedRemovalsResponse>, Status> {
        self.with_obs("StorageAdminService.ListForcedRemovals", || async move {
            let requests = self.forced()?.admin.list().await?;
            Ok(Response::new(pb::ListForcedRemovalsResponse { requests }))
        })
        .await
    }

    async fn missing_voters(
        &self,
        req: Request<pb::MissingVotersRequest>,
    ) -> Result<Response<pb::MissingVotersResponse>, Status> {
        self.with_obs("StorageAdminService.MissingVoters", || async move {
            self.only_a_node(&req, MISSING_VOTERS)?;
            let led = self.forced()?.shards.led_here(req.get_ref().node_id).await;
            let shards = led.into_iter();
            let shards = shards.map(crate::cluster_control::forced::admin::said);
            Ok(Response::new(pb::MissingVotersResponse {
                shards: shards.collect(),
            }))
        })
        .await
    }

    async fn forced_removal_holds(
        &self,
        req: Request<pb::ForcedRemovalHoldsRequest>,
    ) -> Result<Response<pb::ForcedRemovalHoldsResponse>, Status> {
        self.with_obs("StorageAdminService.ForcedRemovalHolds", || async move {
            self.only_a_node(&req, FORCED_REMOVAL_HOLDS)?;
            let holds = self.forced()?.admin.holds(req.get_ref().number).await?;
            Ok(Response::new(pb::ForcedRemovalHoldsResponse { holds }))
        })
        .await
    }

    async fn forward_audit_event(
        &self,
        req: Request<pb::ForwardAuditEventRequest>,
    ) -> Result<Response<pb::ForwardAuditEventResponse>, Status> {
        self.with_obs("StorageAdminService.ForwardAuditEvent", || async move {
            let handler = self.audit_forward.as_ref().ok_or_else(|| {
                Status::failed_precondition("ForwardAuditEvent: no audit group on this node")
            })?;
            // The handler takes the origin from the certificate. A plaintext
            // call passes none: production refuses it, and dev or test
            // binds its declared origin instead (D39a).
            let leaf = peer_leaf(&req);
            let resp = handler
                .handle(leaf.as_deref(), req.into_inner(), std::time::Instant::now())
                .await?;
            Ok(Response::new(resp))
        })
        .await
    }

    async fn operation_records(
        &self,
        req: Request<pb::OperationRecordsRequest>,
    ) -> Result<Response<pb::OperationRecordsResponse>, Status> {
        self.with_obs("StorageAdminService.OperationRecords", || async move {
            let records = self.operation_records.as_ref().ok_or_else(|| {
                Status::failed_precondition("OperationRecords: no audit group on this node")
            })?;
            let id = fabric_caller(&req, OPERATION_RECORDS)?;
            let (voters, me) = (records.voters(), self.self_node_id);
            let caller = admit_node(
                OPERATION_RECORDS,
                id.as_deref(),
                self.production,
                &voters,
                me,
            )?;
            records
                .answer(caller, req.get_ref())
                .await
                .map(Response::new)
        })
        .await
    }

    async fn tenant_retention(
        &self,
        req: Request<pb::TenantRetentionRequest>,
    ) -> Result<Response<pb::TenantRetentionResponse>, Status> {
        self.with_obs("StorageAdminService.TenantRetention", || async move {
            // Without TLS nobody is a keyserver.
            authorize(peer_leaf(&req).as_deref(), TENANT_RETENTION)?;
            let tenant = uuid::Uuid::from_slice(&req.get_ref().tenant_id)
                .map(kiseki_common::ids::OrgId)
                .map_err(|_| Status::invalid_argument("tenant_id: 16 bytes"))?;
            self.retained_of(tenant).await.map(Response::new)
        })
        .await
    }

    async fn set_shard_maintenance(
        &self,
        req: Request<pb::SetShardMaintenanceRequest>,
    ) -> Result<Response<pb::SetShardMaintenanceResponse>, Status> {
        self.with_obs("StorageAdminService.SetShardMaintenance", || async move {
            let m = self.maintenance.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.SetShardMaintenance: maintenance dep not wired",
                )
            })?;
            let admin = caller_identity(&req);
            let r = req.into_inner();
            if r.shard_id.is_empty() {
                return Err(Status::invalid_argument("shard_id is required"));
            }
            // Today only the bootstrap shard exists; the admin RPC
            // accepts that single id (or any id matching it) and
            // rejects everything else with NotFound. W5's
            // SplitShard makes this dynamic.
            let shard = parse_shard_id(&r.shard_id)?;
            if shard != self.bootstrap_shard {
                return Err(Status::not_found(format!("shard {} not found", r.shard_id)));
            }
            // I-A7, route (a): recorded before the flag moves.
            let action = audit_text!["SetShardMaintenance ", shard, " enabled=", r.enabled];
            let set = async {
                m.set(shard, r.enabled);
                Ok(())
            };
            // In the trail of the tenant whose shard it is.
            let tenant = match self.log_store.as_ref() {
                Some(log) => log.shard_health(shard).await.ok().map(|i| i.tenant_id),
                None => None,
            };
            self.audited(&admin, tenant, action, set, |()| AuditText::default())
                .await?;
            // committed_at_log_index = 0 — node-local mutation;
            // W5 will replicate via Raft for cluster-wide effect.
            Ok(Response::new(pb::SetShardMaintenanceResponse {
                committed_at_log_index: 0,
            }))
        })
        .await
    }

    // --- Repair and scrub ---

    async fn trigger_scrub(
        &self,
        req: Request<pb::TriggerScrubRequest>,
    ) -> Result<Response<pb::TriggerScrubResponse>, Status> {
        self.with_obs("StorageAdminService.TriggerScrub", || async move {
            let scrub = self.scrub.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.TriggerScrub: scrub scheduler dep not wired \
                     (single-node cluster — no fabric peers to scrub against)",
                )
            })?;
            let pool_filter = req.into_inner().pool_name;
            let scrub_id = uuid::Uuid::new_v4().to_string();
            // Record the trigger in the repair tracker so
            // operators see it on `ListRepairs`. The scrub-pass
            // outcome lands as additional records when the
            // scheduler runs; this entry covers the trigger
            // itself (in_progress → succeeded on completion).
            if let Some(t) = self.repair_tracker.as_ref() {
                let detail = if pool_filter.is_empty() {
                    format!("scrub_id={scrub_id} pool=*")
                } else {
                    format!("scrub_id={scrub_id} pool={pool_filter}")
                };
                let id = t.start(RepairTrigger::Scrub, ChunkId([0; 32]), detail);
                let t_clone = Arc::clone(t);
                let scrub_handle = Arc::clone(scrub).trigger_now();
                tokio::spawn(async move {
                    // #374 item 6: a panicked or cancelled scrub is a
                    // failure, not a pass with zero counts.
                    match scrub_handle.await {
                        Ok(report) => {
                            let detail = format!(
                                "orphan_deleted={} repaired={} critical={} lost={}",
                                report.orphan.deleted,
                                report.under_replication.repaired,
                                report.under_replication.critical,
                                report.under_replication.lost,
                            );
                            t_clone.update_state(&id, RepairState::Succeeded, Some(detail));
                        }
                        Err(e) => {
                            t_clone.update_state(
                                &id,
                                RepairState::Failed,
                                Some(format!("scrub task did not complete: {e}")),
                            );
                        }
                    }
                });
            } else {
                // No tracker — fire-and-forget the scrub. The
                // returned JoinHandle is dropped intentionally; the
                // scrub task continues running detached.
                drop(Arc::clone(scrub).trigger_now());
            }
            Ok(Response::new(pb::TriggerScrubResponse { scrub_id }))
        })
        .await
    }

    async fn repair_chunk(
        &self,
        req: Request<pb::AdminRepairChunkRequest>,
    ) -> Result<Response<pb::RepairChunkResponse>, Status> {
        self.with_obs("StorageAdminService.RepairChunk", || async move {
            let scrub = self.scrub.as_ref().ok_or_else(|| {
                Status::failed_precondition(
                    "StorageAdminService.RepairChunk: scrub scheduler dep not wired \
                     (single-node cluster — no fabric peers to repair from)",
                )
            })?;
            let chunk_id_hex = req.into_inner().chunk_id_hex;
            let chunk_id = parse_chunk_id_hex(&chunk_id_hex)?;
            let repair_id = if let Some(t) = self.repair_tracker.as_ref() {
                t.record(RepairRecord {
                    repair_id: String::new(),
                    chunk_id,
                    trigger: RepairTrigger::Manual,
                    state: RepairState::InProgress,
                    started_at_ms: now_ms(),
                    finished_at_ms: None,
                    detail: format!("manual repair of {chunk_id_hex}"),
                })
            } else {
                uuid::Uuid::new_v4().to_string()
            };
            // ADR-057 §1 + §2: the audit record is emitted inside the
            // same `Result` arm as the outcome it describes, so a failed
            // repair can never be recorded as a successful one, and a
            // future caller cannot repair without recording.
            let already_healthy = scrub.repair_one_chunk(chunk_id).await.map_err(|e| {
                if let Some(t) = self.repair_tracker.as_ref() {
                    t.update_state(&repair_id, RepairState::Failed, Some(e.clone()));
                }
                self.audit_admin_action(audit_text![
                    "chunk repair of ",
                    chunk_id,
                    " failed (repair_id ",
                    Named(&repair_id),
                    "): ",
                    Reported(&e)
                ]);
                if e.contains("not found") {
                    Status::not_found(e)
                } else {
                    Status::internal(e)
                }
            })?;
            let outcome = if already_healthy {
                "already healthy — no fragments missing"
            } else {
                "repaired"
            };
            if let Some(t) = self.repair_tracker.as_ref() {
                t.update_state(&repair_id, RepairState::Succeeded, Some(outcome.to_owned()));
            }
            self.audit_admin_action(audit_text![
                "chunk repair of ",
                chunk_id,
                " accepted (repair_id ",
                Named(&repair_id),
                "): ",
                outcome
            ]);
            Ok(Response::new(pb::RepairChunkResponse {
                repair_id,
                already_healthy,
            }))
        })
        .await
    }

    async fn list_repairs(
        &self,
        req: Request<pb::ListRepairsRequest>,
    ) -> Result<Response<pb::ListRepairsResponse>, Status> {
        self.with_obs("StorageAdminService.ListRepairs", || async move {
            let mut limit = req.into_inner().limit as usize;
            if limit == 0 {
                limit = 100;
            }
            if limit > 1000 {
                limit = 1000;
            }
            let records = match self.repair_tracker.as_ref() {
                Some(t) => t
                    .recent(limit)
                    .into_iter()
                    .map(|r| pb::RepairRecord {
                        repair_id: r.repair_id,
                        chunk_id_hex: hex_encode_chunk(r.chunk_id.0),
                        trigger: r.trigger.as_wire().to_owned(),
                        state: r.state.as_wire().to_owned(),
                        started_at: format!("ms:{}", r.started_at_ms),
                        finished_at: r
                            .finished_at_ms
                            .map(|ms| format!("ms:{ms}"))
                            .unwrap_or_default(),
                        detail: r.detail,
                    })
                    .collect(),
                // No tracker wired (single-node default); honest empty
                // list, NOT Unimplemented.
                None => Vec::new(),
            };
            Ok(Response::new(pb::ListRepairsResponse { repairs: records }))
        })
        .await
    }
}

impl StorageAdminGrpc {
    /// ADR-010 §3: which namespaces of `tenant` have to be retained and which are held.
    async fn retained_of(
        &self,
        tenant: kiseki_common::ids::OrgId,
    ) -> Result<pb::TenantRetentionResponse, Status> {
        let Some(control) = self.cluster_control.as_ref() else {
            // It takes neither tags nor holds. Whether it is meant to be on its own is for
            // the one who asks to know: with an empty disk and no peers it cannot tell.
            if self.cluster_nodes.len() <= 1 {
                return Ok(pb::TenantRetentionResponse {
                    namespaces: Vec::new(),
                    alone: true,
                });
            }
            return Err(Status::failed_precondition(
                "TenantRetention: this node has no control plane",
            ));
        };
        // All that was committed when it was asked, a tag or the release of a hold
        // included, or no answer.
        let caught_up = control.catch_up(std::time::Duration::from_secs(5)).await;
        caught_up.map_err(|e| Status::unavailable(e.to_string()))?;
        Ok(pb::TenantRetentionResponse {
            namespaces: control.state().retention_of(tenant).await,
            alone: false,
        })
    }

    /// Until W5 wires multi-tenant shard enumeration, the bootstrap
    /// shard belongs to the well-known bootstrap tenant (ID derived
    /// from `u128(1)`). Matches what `runtime::run_main` installs.
    fn bootstrap_tenant_string() -> String {
        uuid::Uuid::from_u128(1).to_string()
    }

    /// Data-port address of node `id`, from the admin peer map.
    fn admin_addr_of(&self, id: u64) -> Option<String> {
        self.admin_peers
            .iter()
            .find(|(pid, _)| *pid == id)
            .map(|(_, addr)| addr.clone())
    }

    /// The node that should run a topology operation on `shard`: its Raft
    /// leader. `None` means run here — this node leads it, the request was
    /// already forwarded once (no second hop), there is no cluster wiring,
    /// or no leader appeared within ~3 s (the local path then retries and
    /// surfaces the error).
    async fn shard_leader_elsewhere(
        &self,
        meta: &tonic::metadata::MetadataMap,
        shard: ShardId,
    ) -> Option<(u64, String)> {
        if meta.contains_key(ADMIN_FORWARDED_HEADER)
            || self.cluster_control.is_none()
            || self.admin_peers.is_empty()
        {
            return None;
        }
        let log = self.log_store.as_ref()?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            if let Ok(info) = log.shard_health(shard).await {
                if let Some(leader) = info.leader {
                    if leader.0 == self.self_node_id {
                        return None;
                    }
                    return self.admin_addr_of(leader.0).map(|a| (leader.0, a));
                }
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    /// The shards' logs decide a split or a merge, not the node that says how
    /// it went (D41): a forwarded outcome has to be in this node's replicas of
    /// them. One without a reservation is judged by apply, if none can come any
    /// more: an id is used once, and a number too. Otherwise it could be
    /// reserved between here and there.
    async fn is_decided(
        &self,
        control: &crate::cluster_control::OpenRaftControlStore,
        cmd: &crate::cluster_control::ControlCommand,
    ) -> Result<(), Status> {
        use crate::cluster_control::ControlCommand as C;
        let state = control.state();
        // Before the reservation is read, so that one made in between counts.
        let (shard, number, over) = match cmd {
            C::RecordSplit {
                source_shard_id: source,
                new_shard_id: new,
                ..
            }
            | C::AbandonSplit {
                source_shard_id: source,
                new_shard_id: new,
            } => {
                let over = !state.is_new_shard(*new).await;
                let reserved = state.prepared_split(*source).await;
                let reserved = reserved.filter(|p| p.new == *new);
                (*source, reserved.map(|p| p.number), over)
            }
            C::RecordMerge {
                number,
                lower_shard_id: lower,
                ..
            }
            | C::AbandonMerge {
                number,
                lower_shard_id: lower,
                ..
            } => {
                let over = control.applied_index() >= *number;
                let reserved = state.prepared_merge(*lower).await;
                let reserved = reserved.filter(|p| p.number == *number);
                (*lower, reserved.map(|p| p.number), over)
            }
            _ => return Ok(()),
        };
        let Some(number) = number else {
            if over {
                return Ok(());
            }
            return Err(Status::unavailable(format!(
                "SubmitControlCommand: {cmd}: nothing like it is reserved here"
            )));
        };
        let deadline = std::time::Instant::now() + SPLIT_SEEN_WITHIN;
        while let Some(store) = self.raft_store.as_ref() {
            let log = store.splits(shard).await;
            let decided = match cmd {
                C::RecordSplit { .. } => log.is_ok_and(|log| log.child(number).is_some()),
                C::RecordMerge { upper_shard_id, .. } => {
                    store.has_joined(*upper_shard_id, shard).await
                }
                _ => log.is_ok_and(|log| log.ruled_out(number)),
            };
            if decided {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Err(Status::unavailable(format!(
            "SubmitControlCommand: {cmd}: the log of the shard does not say so on this node"
        )))
    }

    /// Split `shard` into itself and `new` (I-L17, ADR-033 §3a). This node
    /// leads it. The control plane reserves the split, and the split driver
    /// ([`crate::split_driver`]) carries it through; here it is only awaited.
    async fn split_in_cluster(
        &self,
        control: &crate::cluster_control::OpenRaftControlStore,
        shard: ShardId,
        new: ShardId,
    ) -> Result<Response<pb::SplitShardResponse>, Status> {
        use crate::cluster_control::state_machine::ShardOwner;
        let (id, refused) = (shard.0, Status::failed_precondition);
        let deadline = std::time::Instant::now() + SPLIT_ANSWER_WAIT;
        // An older map could still have the range before the last split.
        let current = control.catch_up(MAP_SEEN_WITHIN).await;
        current.map_err(|e| Status::unavailable(format!("SplitShard: {e}")))?;
        let ShardOwner::Mapped(namespace_id) = control.state().split_owner(shard).await else {
            return Err(refused(format!(
                "SplitShard: shard {id} is in no namespace's map, or in several; nothing would \
                 route to a new shard"
            )));
        };
        let raft_store = self.raft_store.as_ref();
        let raft_store = raft_store.ok_or_else(|| refused("SplitShard: no shard store".into()))?;
        let midpoint = control.state().split_midpoint(shard).await;
        let midpoint = midpoint.ok_or_else(|| {
            refused(kiseki_log::error::LogError::ShardRangeIndivisible(shard).to_string())
        })?;
        // The new shard's rows come from the source's nodes.
        let members = raft_store.membership_view(shard);
        let members = members.map_or_else(Vec::new, |view| view.voters.into_iter().collect());
        let cmd = crate::cluster_control::ControlCommand::PrepareSplit {
            namespace_id: namespace_id.clone(),
            source_shard_id: shard,
            new_shard_id: new,
            midpoint,
            new_leader: kiseki_common::ids::NodeId(self.self_node_id),
            new_members: members
                .into_iter()
                .map(kiseki_common::ids::NodeId)
                .collect(),
        };
        let state = control.state();
        let mut seen = false;
        if let Err(refused) = self.submit_control(cmd, "SplitShard").await {
            // Nobody else knows the id. If the control plane does, an answer
            // was lost and this one is about the second try.
            seen = !state.is_new_shard(new).await;
            if !seen {
                return Err(refused);
            }
        }
        while std::time::Instant::now() < deadline {
            if state.split_owner(new).await == ShardOwner::Mapped(namespace_id.clone()) {
                return Ok(Response::new(pb::SplitShardResponse {
                    left_shard_id: id.to_string(),
                    right_shard_id: new.0.to_string(),
                    committed_at_log_index: 0,
                }));
            }
            // It is in the map or reserved, from when this node has applied
            // the reservation until it is given up.
            let prepared = state.prepared_splits().await;
            let reserved = prepared.iter().any(|p| p.new == new);
            if seen && !reserved && state.split_owner(new).await == ShardOwner::Unknown {
                return Err(Status::aborted(format!(
                    "SplitShard: the split of shard {id} was given up, and nothing has changed; \
                     its voters did not stop in time, or the new shard got no leader"
                )));
            }
            seen |= reserved;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        Err(Status::deadline_exceeded(format!(
            "SplitShard: the split of shard {id} into {} is still under way; ListShards shows \
             when it is made",
            new.0
        )))
    }

    /// Forward `SplitShard` to the source shard's leader, once.
    #[tracing::instrument(skip(self, req), fields(self_node_id = self.self_node_id))]
    async fn forward_split_to_source_leader(
        &self,
        req: &Request<pb::SplitShardRequest>,
    ) -> Result<Option<Response<pb::SplitShardResponse>>, Status> {
        let Ok(shard) = parse_shard_id(&req.get_ref().shard_id) else {
            return Ok(None);
        };
        let Some((leader_id, addr)) = self.shard_leader_elsewhere(req.metadata(), shard).await
        else {
            return Ok(None);
        };
        tracing::debug!(
            leader_id,
            "SplitShard: forwarding to the source shard's leader"
        );
        if let Some(m) = self.cluster_control_metrics.as_ref() {
            m.record_forwarded(crate::cluster_control::metrics::op::RECORD_SPLIT);
        }
        let mut fwd = Request::new(req.get_ref().clone());
        fwd.metadata_mut().insert(
            ADMIN_FORWARDED_HEADER,
            tonic::metadata::MetadataValue::from_static("1"),
        );
        let mut client = open_admin_channel(&addr, self.peer_tls.as_ref()).await?;
        let resp = client
            .split_shard(fwd)
            .await
            .map_err(|s| forwarded_admin_status("SplitShard", leader_id, &addr, &s))?;
        Ok(Some(resp))
    }

    /// Merge `lower` into `upper` (I-L14, ADR-034 §2a). The control plane
    /// reserves the merge, and the split driver ([`crate::split_driver`])
    /// carries it through; here it is only awaited.
    async fn merge_in_cluster(
        &self,
        control: &crate::cluster_control::OpenRaftControlStore,
        lower: ShardId,
        upper: ShardId,
    ) -> Result<Response<pb::MergeShardsResponse>, Status> {
        use crate::cluster_control::state_machine::ShardOwner;
        use crate::cluster_control::ControlCommand;
        let deadline = std::time::Instant::now() + SPLIT_ANSWER_WAIT;
        let cmd = ControlCommand::PrepareMerge {
            lower_shard_id: lower,
            upper_shard_id: upper,
        };
        let state = control.state();
        let made = || {
            Response::new(pb::MergeShardsResponse {
                merged_shard_id: upper.0.to_string(),
                committed_at_log_index: 0,
            })
        };
        if let Err(refused) = self.submit_control(cmd, "MergeShards").await {
            // The answer to the first try was lost, and it is made already.
            if state.split_owner(lower).await == ShardOwner::Merged(upper) {
                return Ok(made());
            }
            return Err(refused);
        }
        // From here on this node knows of the reservation, until it ends.
        let mut known = control.catch_up(MAP_SEEN_WITHIN).await.is_ok();
        while std::time::Instant::now() < deadline {
            let reserved = state.prepared_merge(lower).await;
            let reserved = reserved.is_some_and(|p| p.upper == upper);
            if state.split_owner(lower).await == ShardOwner::Merged(upper) {
                return Ok(made());
            }
            known |= reserved;
            if known && !reserved {
                return Err(Status::aborted(format!(
                    "MergeShards: the merge of shard {} was given up, and nothing has changed; \
                     its voters did not stop in time, or shard {} could not take its part",
                    lower.0, upper.0
                )));
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        Err(Status::deadline_exceeded(format!(
            "MergeShards: the merge of shard {} into {} is still under way; ListShards shows when \
             it is made",
            lower.0, upper.0
        )))
    }

    /// Commit `cmd` through the control-plane Raft group from any node:
    /// locally when this node leads it, otherwise through the leader's
    /// `SubmitControlCommand`. Retries leader changes for 15 s, then
    /// answers `Unavailable` naming the last error.
    async fn submit_control(
        &self,
        cmd: crate::cluster_control::ControlCommand,
        op: &'static str,
    ) -> Result<Option<crate::cluster_control::ControlResponse>, Status> {
        let ctrl = self.cluster_control.as_ref().ok_or_else(|| {
            Status::failed_precondition(format!("{op}: no control plane on this node"))
        })?;
        let json = serde_json::to_vec(&cmd)
            .map_err(|e| Status::internal(format!("{op}: encode control command: {e}")))?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut last: String;
        loop {
            match ctrl.raft().current_leader().await {
                Some(leader) if leader == self.self_node_id => match ctrl.submit(cmd.clone()).await
                {
                    Ok(response) => {
                        // A refusal from apply is deterministic: never retried.
                        refused_by_control_plane(op, &response)?;
                        return Ok(Some(response));
                    }
                    Err(e) => last = e.to_string(),
                },
                Some(leader) => match self.admin_addr_of(leader) {
                    Some(addr) => match open_admin_channel(&addr, self.peer_tls.as_ref()).await {
                        Ok(mut client) => match client
                            .submit_control_command(pb::SubmitControlCommandRequest {
                                command_json: json.clone(),
                                wait_for_voters: false,
                            })
                            .await
                        {
                            Ok(_) => return Ok(None),
                            // A definitive refusal keeps its code and is not
                            // retried; only transient failures are.
                            Err(s) if !forward_error_is_transient(s.code()) => {
                                return Err(Status::new(
                                    s.code(),
                                    format!("{op}: node-{leader}: {}", s.message()),
                                ))
                            }
                            Err(s) => last = format!("node-{leader}: {}", s.message()),
                        },
                        Err(s) => last = s.message().to_owned(),
                    },
                    None => last = format!("control-plane leader {leader} is not an admin peer"),
                },
                None => last = "no control-plane leader".to_owned(),
            }
            if std::time::Instant::now() >= deadline {
                return Err(Status::unavailable(format!(
                    "{op}: control-plane submit failed: {last}"
                )));
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }

    /// Build an `AdminShardInfo` from a shard store's own `ShardInfo`.
    ///
    /// Every field comes from the store rather than from this service's
    /// construction-time guesses, which is what makes `range_start` /
    /// `range_end`, `last_applied_log_index` and `entry_count` mean
    /// anything. `bootstrap_admin_shard_info` below is the fallback for a
    /// runtime with no shard-store handle, and reports the fields it
    /// cannot know as empty or zero.
    fn admin_shard_info_from(info: &kiseki_log::shard::ShardInfo) -> pb::AdminShardInfo {
        pb::AdminShardInfo {
            shard_id: info.shard_id.0.to_string(),
            tenant_id: info.tenant_id.0.to_string(),
            leader_node: info
                .leader
                .map_or_else(String::new, |n| format!("node-{}", n.0)),
            members: info
                .raft_members
                .iter()
                .map(|n| format!("node-{}", n.0))
                .collect(),
            last_applied_log_index: info.tip.0,
            maintenance: matches!(info.state, kiseki_log::shard::ShardState::Maintenance),
            entry_count: info.delta_count,
            range_start: info.range_start.to_vec(),
            range_end: info.range_end.to_vec(),
        }
    }

    fn bootstrap_admin_shard_info(&self) -> pb::AdminShardInfo {
        let leader_node = if self.self_node_id == 0 {
            String::new()
        } else {
            format!("node-{}", self.self_node_id)
        };
        let members = if self.cluster_nodes.is_empty() {
            vec![leader_node.clone()]
        } else {
            self.cluster_nodes
                .iter()
                .map(|id| format!("node-{id}"))
                .collect()
        };
        pb::AdminShardInfo {
            shard_id: self.bootstrap_shard.0.to_string(),
            tenant_id: Self::bootstrap_tenant_string(),
            leader_node,
            members,
            // Without a raft handle we can't report last_applied
            // accurately. W5 will plumb it.
            last_applied_log_index: 0,
            maintenance: false,
            entry_count: 0,
            // No shard-store handle: the key range is unknown, and an
            // empty `bytes` says so rather than claiming [0, 0).
            range_start: Vec::new(),
            range_end: Vec::new(),
        }
    }
}

/// Re-wrap a downstream `Status` from a forwarded admin RPC while
/// PRESERVING its gRPC code. The leader's typed refusal (e.g.
/// `FAILED_PRECONDITION` for `DeltaLogPruned`, GH #223/#237) must
/// reach the originating client unchanged — blanket-rewrapping as
/// `Unavailable` destroys the error contract at the admin boundary
/// and turns a permanent refusal into a retry-forever signal.
///
/// Only genuine transport faults become `Unavailable`: tonic
/// surfaces client-side transport failures mid-RPC as
/// `Code::Unknown` (h2 / hyper errors carry no gRPC status), and
/// connect failures are already mapped in `open_admin_channel`. Our
/// admin handlers never return `Unknown` deliberately — every typed
/// error maps to a specific code (`kiseki_log::grpc::to_status`).
fn forwarded_admin_status(op: &str, leader_id: u64, leader_addr: &str, s: &Status) -> Status {
    let code = match s.code() {
        Code::Unknown => Code::Unavailable,
        c => c,
    };
    Status::new(
        code,
        format!(
            "{op}: forward to leader node-{leader_id} ({leader_addr}): {}",
            s.message(),
        ),
    )
}

/// Build a plaintext tonic gRPC channel to a peer's data-port and
/// wrap it in a `StorageAdminServiceClient`. Used by the forwarding
/// path that sends non-leader admin RPCs to the control-plane
/// leader's `StorageAdminService`.
///
/// Plaintext today because the BDD harness boots without mTLS and
/// production mTLS is wired separately on the data port; the same
/// helper would gain a TLS branch when admin-cluster mTLS lands.
/// Set on an admin RPC forwarded to the node that leads the shard, so the
/// receiver runs it locally instead of forwarding again.
const ADMIN_FORWARDED_HEADER: &str = "x-kiseki-admin-forwarded";

/// How long `SplitShard` waits for the split, or for a refusal. Shorter than a
/// forwarded call lasts ([`open_admin_channel`]). The split goes on without it.
const SPLIT_ANSWER_WAIT: std::time::Duration = std::time::Duration::from_secs(18);

/// How far this node's replica of a shard's log may be behind the shard's
/// leader when that reports the outcome of a split.
const SPLIT_SEEN_WITHIN: std::time::Duration = std::time::Duration::from_secs(1);

/// How long `SplitShard` waits for this node to have the current map. A node
/// that opens the shard of the split before applies nothing meanwhile: up to
/// 3 s were seen.
const MAP_SEEN_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a forwarded `wait_for_voters` command waits for every voter.
pub(crate) const CONTROL_VOTER_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Whether `SubmitControlCommand` may carry `cmd`: only the commands a
/// follower forwards to the control-plane leader. Exhaustive, with no `_`
/// arm, so a new command does not compile until it is classified (ADR-057
/// §2b.2).
const fn forwardable(cmd: &crate::cluster_control::ControlCommand) -> bool {
    use crate::cluster_control::ControlCommand as C;
    match cmd {
        // `SplitShard` on a source leader that does not lead the control
        // plane; retention holds, access requests and their answers taken
        // by a follower; a gateway's first touch (`first_touch_shape`).
        C::RecordSplit { .. }
        | C::PrepareSplit { .. }
        | C::AbandonSplit { .. }
        | C::PrepareMerge { .. }
        | C::RecordMerge { .. }
        | C::AbandonMerge { .. }
        | C::MakeNamespace { .. }
        | C::SetRetentionHold { .. }
        | C::ReleaseRetentionHold { .. }
        | C::RecordAccessRequest { .. }
        | C::AnswerAccessRequest { .. } => true,
        // An operator's, submitted by the node that is asked.
        C::CreateNamespace { .. }
        // Proposed locally by the node that decides them, or (placement
        // policy, workload params) by nothing in production.
        | C::UpsertNodeInventory { .. }
        | C::SetPlacementPolicy { .. }
        | C::SetWorkloadParams { .. }
        | C::SetNodeEvicted { .. }
        | C::SetNodeDraining { .. }
        | C::SetClusterProfile { .. }
        // S3 access keys are the tenant's admin's, whom the leader asks for a
        // certificate: a node cannot make one for it (ADR-058 D2).
        | C::RecordAccessKey { .. }
        | C::RevokeAccessKey { .. }
        // So are the rights inside a tenant (ADR-059 D8).
        | C::SetNamespaceRights { .. }
        | C::SetTenantRights { .. }
        | C::SetTenantProviders { .. }
        | C::SetTenantServices { .. }
        // And which records are kept of what is done with its data (I-NG7).
        | C::SetOperationRecords { .. }
        // And how long its namespaces are kept as they were (I-V4).
        | C::SetLongestPin { .. }
        // A cluster admin's, whom the leader asks for a certificate: no node speaks
        // for a person (ADR-047 R3-13).
        | C::ProposeForcedRemoval { .. }
        | C::AnswerForcedRemoval { .. }
        // Tags and read bounds are set at the leader, by an admin.
        | C::RecordTenantTags { .. }
        | C::SetReadStaleness { .. } => false,
    }
}

/// Admission for node-to-node admin RPCs (`SubmitControlCommand`): under
/// TLS the caller must present a fabric node certificate. A plaintext
/// server (no TLS connect info) has the posture of every other admin RPC.
/// The caller's leaf certificate, or `None` on a plaintext connection or
/// without a client certificate.
fn peer_leaf<T>(req: &Request<T>) -> Option<Vec<u8>> {
    req.extensions()
        .get::<tonic::transport::server::TlsConnectInfo<tonic::transport::server::TcpConnectInfo>>()
        .and_then(tonic::transport::server::TlsConnectInfo::peer_certs)
        .and_then(|certs| certs.first().map(|c| c.as_ref().to_vec()))
}

/// Whether a forwarded control command's failure may be retried. Only
/// transport-level failures are; a refusal keeps its code and returns at
/// once (D41 architect verdict: `submit_control` used to retry
/// `PERMISSION_DENIED` for 15 s and answer `UNAVAILABLE`).
const fn forward_error_is_transient(code: tonic::Code) -> bool {
    matches!(
        code,
        tonic::Code::Unavailable
            | tonic::Code::Unknown
            | tonic::Code::DeadlineExceeded
            | tonic::Code::Cancelled
            | tonic::Code::Aborted
            | tonic::Code::ResourceExhausted
    )
}

/// A deterministic refusal from control-plane apply, as
/// `FAILED_PRECONDITION` (D41 architect verdict). Every other response
/// passes.
pub(crate) fn refused_by_control_plane(
    op: &str,
    response: &crate::cluster_control::ControlResponse,
) -> Result<(), Status> {
    use crate::cluster_control::ControlResponse as R;
    match response {
        R::SplitRejected { reason }
        | R::MergeRejected { reason }
        | R::PolicyRejected { reason }
        | R::ForcedRemovalRejected { reason }
        | R::AccessRejected { reason } => Err(Status::failed_precondition(format!(
            "{op}: refused by the control plane: {reason}"
        ))),
        R::NamespaceExists { namespace_id } => Err(Status::already_exists(format!(
            "{op}: namespace {namespace_id} already exists"
        ))),
        R::HoldExists { hold_id } => Err(Status::already_exists(format!(
            "{op}: another hold has the id {hold_id:?}; nothing was changed"
        ))),
        _ => Ok(()),
    }
}

/// What the record of a forwarded command is: type, the tenant whose trail it
/// goes in, and what it does. A split is its shard's owner's, whatever
/// namespace the command names.
async fn relayed(
    state: &crate::cluster_control::ControlStateMachine,
    log: Option<&(dyn kiseki_log::LogOps + Send + Sync)>,
    cmd: &crate::cluster_control::ControlCommand,
) -> (
    kiseki_audit::event::AuditEventType,
    Option<kiseki_common::ids::OrgId>,
    AuditText,
) {
    use crate::cluster_control::commands::RetentionHoldScope as Scope;
    use crate::cluster_control::state_machine::ShardOwner;
    use crate::cluster_control::ControlCommand as C;
    use kiseki_audit::event::AuditEventType::{AdminAction, PolicyChange};
    let org = |id: &str| {
        uuid::Uuid::parse_str(id)
            .ok()
            .map(kiseki_common::ids::OrgId)
    };
    let held = |scope: Option<Scope>| async move {
        match scope {
            Some(Scope::Org(o)) => Some(o),
            Some(Scope::Namespace(ns)) => state.namespace_tenant(&ns).await,
            None => None,
        }
    };
    match cmd {
        C::RecordSplit {
            source_shard_id: source,
            new_shard_id: new,
            ..
        }
        | C::PrepareSplit {
            source_shard_id: source,
            new_shard_id: new,
            ..
        }
        | C::AbandonSplit {
            source_shard_id: source,
            new_shard_id: new,
        }
        | C::PrepareMerge {
            lower_shard_id: source,
            upper_shard_id: new,
        }
        | C::RecordMerge {
            lower_shard_id: source,
            upper_shard_id: new,
            ..
        }
        | C::AbandonMerge {
            lower_shard_id: source,
            upper_shard_id: new,
            ..
        } => {
            let tenant = match (state.split_owner(*source).await, log) {
                (ShardOwner::Mapped(ns), _) => state.namespace_tenant(&ns).await,
                (_, Some(log)) => log.shard_health(*source).await.ok().map(|h| h.tenant_id),
                _ => None,
            };
            let what = audit_text![cmd, ": shards ", source, " and ", new];
            (AdminAction, tenant, what)
        }
        C::CreateNamespace { tenant_id, .. } | C::MakeNamespace { tenant_id, .. } => {
            (AdminAction, Some(*tenant_id), audit_text![cmd])
        }
        C::SetRetentionHold { record, .. } => {
            (PolicyChange, held(Some(record.scope.clone())).await, {
                let scope = match &record.scope {
                    Scope::Org(org) => audit_text!["org ", org],
                    Scope::Namespace(ns) => audit_text!["namespace ", Typed(ns)],
                };
                audit_text![cmd, " on ", scope, ", reason ", Typed(&record.reason)]
            })
        }
        C::ReleaseRetentionHold { hold_id } => {
            let scope = state.retention_hold(hold_id).await.map(|h| h.scope);
            (PolicyChange, held(scope).await, audit_text![cmd])
        }
        C::RecordAccessRequest { request } => (
            AdminAction,
            org(&request.tenant_id),
            audit_text![
                cmd,
                " by ",
                Typed(&request.requester_id),
                " for ",
                Named(&format!("{:?}", request.scope)),
                " ",
                Typed(&request.scope_target),
                ", ",
                Named(&format!("{:?}", request.access_level)),
                ", ",
                request.duration_hours,
                " h"
            ],
        ),
        C::AnswerAccessRequest { request_id, .. } => {
            let asked = state.access_request(request_id).await;
            let tenant = asked.and_then(|r| org(&r.tenant_id));
            (AdminAction, tenant, audit_text![cmd])
        }
        // Not forwardable.
        _ => (AdminAction, None, audit_text![cmd]),
    }
}

/// I-A7: a forwarded `MakeNamespace` is a gateway's first touch and nothing
/// more: one new shard over the whole key range, placed on voters, with no
/// policy. A storage node cannot choose a layout or a policy this way, or
/// put a shard that is in use into a second map.
async fn first_touch_shape(
    state: &crate::cluster_control::ControlStateMachine,
    voters: &[(u64, String)],
    cmd: &crate::cluster_control::ControlCommand,
) -> Result<(), Status> {
    use crate::cluster_control::ControlCommand as C;
    let C::MakeNamespace {
        namespace_id,
        shards,
        fidelity,
        name,
        ..
    } = cmd
    else {
        return Ok(());
    };
    // Apply answers `NamespaceExists` and changes nothing. A forward sent
    // again after its first reply was lost ends here.
    if state.namespace(namespace_id).await.is_some() {
        return Ok(());
    }
    let denied = |why: &str| {
        Err(Status::permission_denied(format!(
            "SubmitControlCommand: a forwarded MakeNamespace {why}"
        )))
    };
    if name.is_none() {
        return denied("has a name");
    }
    let [shard] = shards.as_slice() else {
        return denied("has one shard");
    };
    if shard.range_start != [0; 32] || shard.range_end != [0xff; 32] {
        return denied("covers the whole key range");
    }
    if *fidelity != crate::cluster_control::NamespaceFidelity::default() {
        return denied("carries no policy");
    }
    let is_voter = |n: &kiseki_common::ids::NodeId| voters.iter().any(|(id, _)| *id == n.0);
    if !is_voter(&shard.leader_node) || !shard.members.iter().all(is_voter) {
        return denied("is placed on voters");
    }
    if !state.is_new_shard(shard.shard_id).await {
        return denied("names a new shard");
    }
    Ok(())
}

/// Who may propose `cmd` through `SubmitControlCommand` (D41, owner
/// 2026-12-21: a node credential acting outside its forwarding role is
/// inside A-E4, so it is bound, not trusted).
///
/// - `fabric_id` is the certificate's unique fabric id, or `None` on a
///   plaintext call. Production refuses plaintext. Dev and test admit it
///   unbound, as before (ADR-025 amended).
/// - A fabric id must bind to exactly one current control-plane voter
///   other than this node: a leader never forwards to itself.
/// - A `PrepareSplit` names its new shard's leader; the source leader that
///   forwards it names itself, so `new_leader` must be the caller. What
///   follows is bound by the reservation that it makes.
///
/// Returns the caller's voter id, or `None` for an unbound dev/test call.
fn admit_control_forward(
    fabric_id: Option<&str>,
    production: bool,
    voters: &[(u64, String)],
    self_id: u64,
    cmd: &crate::cluster_control::ControlCommand,
) -> Result<Option<u64>, Status> {
    let denied = |why: String| Status::permission_denied(format!("SubmitControlCommand: {why}"));
    let caller = admit_node(
        SUBMIT_CONTROL_COMMAND,
        fabric_id,
        production,
        voters,
        self_id,
    )?;
    let Some(caller) = caller else {
        return Ok(None);
    };
    if let crate::cluster_control::ControlCommand::PrepareSplit { new_leader, .. } = cmd {
        if new_leader.0 != caller {
            return Err(denied(format!(
                "a forwarded split must name its caller (node {caller}) as the new \
                 shard's leader, not node {}",
                new_leader.0
            )));
        }
    }
    Ok(Some(caller))
}

/// What a node asks another one by.
pub(crate) type AdminClient =
    kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient<
        tonic::transport::Channel,
    >;

pub(crate) async fn open_admin_channel(
    addr: &str,
    tls: Option<&tonic::transport::ClientTlsConfig>,
) -> Result<AdminClient, Status> {
    // Before 2026-12-19 this always dialled `http://`, so on a TLS
    // cluster every forward failed at the handshake.
    let scheme = if tls.is_some() { "https" } else { "http" };
    let url = format!("{scheme}://{addr}");
    let mut endpoint = tonic::transport::Endpoint::from_shared(url.clone())
        .map_err(|e| Status::internal(format!("admin endpoint parse {url}: {e}")))?
        .connect_timeout(std::time::Duration::from_secs(2))
        .timeout(std::time::Duration::from_secs(20));
    if let Some(tls) = tls {
        let host = addr.rsplit_once(':').map_or(addr, |(h, _)| h);
        endpoint = endpoint
            .tls_config(tls.clone().domain_name(host.trim_matches(['[', ']'])))
            .map_err(|e| Status::internal(format!("admin TLS config {url}: {e}")))?;
    }
    let channel = endpoint
        .connect()
        .await
        .map_err(|e| Status::unavailable(format!("admin connect {url}: {e}")))?;
    Ok(kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient::new(channel))
}

fn hex_encode_chunk(bytes: [u8; 32]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(64);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Decode a 64-char hex string into a `ChunkId`. Returns
/// `InvalidArgument` on length or character errors so the admin
/// RPC surfaces the real reason instead of `Internal`.
fn parse_chunk_id_hex(s: &str) -> Result<ChunkId, Status> {
    if s.len() != 64 {
        return Err(Status::invalid_argument(format!(
            "chunk_id_hex must be 64 chars (32 bytes hex); got {}",
            s.len()
        )));
    }
    let mut out = [0u8; 32];
    for (i, byte_out) in out.iter_mut().enumerate() {
        let off = i * 2;
        *byte_out = u8::from_str_radix(&s[off..off + 2], 16)
            .map_err(|e| Status::invalid_argument(format!("chunk_id_hex byte {i}: {e}")))?;
    }
    Ok(ChunkId(out))
}

/// Parse a `ShardId` from its textual UUID form. `InvalidArgument`
/// on a malformed string.
fn parse_shard_id(s: &str) -> Result<ShardId, Status> {
    let u =
        uuid::Uuid::parse_str(s).map_err(|e| Status::invalid_argument(format!("shard_id: {e}")))?;
    Ok(ShardId(u))
}

/// Parse the `device_class` wire string into [`DeviceClass`].
/// Mirrors `device_class_to_wire`.
fn parse_device_class(s: &str) -> Result<DeviceClass, Status> {
    match s.to_ascii_lowercase().as_str() {
        "" | "nvme_ssd" | "nvme" => Ok(DeviceClass::NvmeSsd),
        "ssd" | "sata_ssd" => Ok(DeviceClass::Ssd),
        "hdd" => Ok(DeviceClass::Hdd),
        "mixed" => Ok(DeviceClass::Mixed),
        other => Err(Status::invalid_argument(format!(
            "device_class {other} not recognized; expected one of nvme_ssd / ssd / hdd / mixed",
        ))),
    }
}

/// Parse a (`durability_kind`, `replication_copies`,
/// `ec_data_shards`, `ec_parity_shards`) tuple into
/// [`DurabilityStrategy`]. Validates per ADR-005 / ADR-025:
/// replication copies in 2..=5; EC data shards in 2..=16; EC
/// parity shards in 1..=8.
fn parse_durability(
    kind: &str,
    replication_copies: u32,
    ec_data_shards: u32,
    ec_parity_shards: u32,
) -> Result<DurabilityStrategy, Status> {
    match kind {
        "replication" => {
            if !(2..=5).contains(&replication_copies) {
                return Err(Status::invalid_argument(format!(
                    "replication_copies = {replication_copies} out of [2, 5]",
                )));
            }
            // Bounds-checked above → fits in u8.
            Ok(DurabilityStrategy::Replication {
                copies: u8::try_from(replication_copies).expect("validated"),
            })
        }
        "erasure_coding" | "ec" => {
            if !(2..=16).contains(&ec_data_shards) {
                return Err(Status::invalid_argument(format!(
                    "ec_data_shards = {ec_data_shards} out of [2, 16]",
                )));
            }
            if !(1..=8).contains(&ec_parity_shards) {
                return Err(Status::invalid_argument(format!(
                    "ec_parity_shards = {ec_parity_shards} out of [1, 8]",
                )));
            }
            Ok(DurabilityStrategy::ErasureCoding {
                data_shards: u8::try_from(ec_data_shards).expect("validated"),
                parity_shards: u8::try_from(ec_parity_shards).expect("validated"),
            })
        }
        // ADR-024 amendment §"three-tier durability by size band":
        // `Inline` carries no replication/EC count — the per-shard
        // Raft topology provides the replication.
        "inline" => Ok(DurabilityStrategy::Inline),
        other => Err(Status::invalid_argument(format!(
            "durability_kind {other} not recognized; expected `replication`, `erasure_coding`, or `inline`",
        ))),
    }
}

/// Parse the (optional) `role` string from a `CreatePoolRequest` into
/// a [`kiseki_chunk::pool::PoolRole`]. Empty input → default
/// (`Chunk`), preserving back-compat with pre-amendment clients.
fn parse_pool_role(s: &str) -> Result<kiseki_chunk::pool::PoolRole, Status> {
    use kiseki_chunk::pool::PoolRole;
    match s.to_ascii_lowercase().as_str() {
        "" | "chunk" => Ok(PoolRole::Chunk),
        "metadata" => Ok(PoolRole::Metadata),
        "inline" => Ok(PoolRole::Inline),
        other => Err(Status::invalid_argument(format!(
            "role {other} not recognized; expected one of chunk / metadata / inline",
        ))),
    }
}

/// Wall-clock now in Unix-millis. Shared with `RepairTracker` —
/// keep the function here so `RepairChunk` can stamp records
/// without pulling in another crate's helper.
/// Wrap a `broadcast::Receiver<T>` into a tonic-compatible
/// `Stream<Item = Result<T, Status>>`. Filtered: items for which
/// `keep` returns `false` are silently skipped. On `Lagged`, the
/// stream emits one `ResourceExhausted` and closes (operator
/// reconnects to resume). On `Closed`, the stream ends.
fn broadcast_to_stream_filtered<T, F>(
    rx: tokio::sync::broadcast::Receiver<T>,
    keep: F,
) -> impl tokio_stream::Stream<Item = Result<T, Status>> + Send
where
    T: Clone + Send + 'static,
    F: Fn(&T) -> bool + Send + 'static,
{
    use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
    use tokio_stream::wrappers::BroadcastStream;
    use tokio_stream::StreamExt as _;
    BroadcastStream::new(rx).filter_map(move |r| match r {
        Ok(v) => {
            if keep(&v) {
                Some(Ok(v))
            } else {
                None
            }
        }
        Err(BroadcastStreamRecvError::Lagged(n)) => Some(Err(Status::resource_exhausted(format!(
            "subscriber lagged by {n} events; reconnect"
        )))),
    })
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

// ===========================================================================
// Tests — one per RPC. Real-impl assertions for landed RPCs;
// `_unimplemented_until_w*` for pending ones. The cardinality
// guards at the end keep the proto / impl / test counts in lockstep.
// ===========================================================================

/// The caller's identity, put in the request extensions by
/// [`StorageAdminAuthz`]: `CN=<cn>` for a cluster admin, `CN=<cn>
/// (<role>)` for an SRE (I-A6 attributes admin actions to it).
#[derive(Clone, Debug)]
pub struct AdminIdentity(pub String);

/// The cluster admin who calls `rpc`, by the certificate: a person, and nobody without TLS
/// (ADR-047 R3-13).
fn person<T>(req: &Request<T>, rpc: &str) -> Result<String, Status> {
    let who = peer_leaf(req).and_then(|leaf| kiseki_transport::roles::admin_person(&leaf));
    who.ok_or_else(|| {
        Status::permission_denied(format!(
            "{rpc} takes a cluster admin's own certificate (OU=admin and a name)"
        ))
    })
}

/// Who called: the [`AdminIdentity`] the interceptor found, or, on a node
/// without TLS (no interceptor, no certificate), a marker saying so.
fn caller_identity<T>(req: &Request<T>) -> String {
    req.extensions()
        .get::<AdminIdentity>()
        .map_or_else(|| "unauthenticated (no TLS)".to_owned(), |a| a.0.clone())
}

/// D29f, ADR-025 §H5 `sre-on-call`: read-only (List*, Get*, Status,
/// Health streams). A closed table of exact RPC names.
pub const SRE_ON_CALL_RPCS: &[&str] = &[
    "ListDevices",
    "GetDevice",
    "ListPools",
    "GetPool",
    "GetTuningParams",
    "ClusterStatus",
    "PoolStatus",
    "DeviceHealth",
    "IOStats",
    "ListShards",
    "GetShard",
    "ListRepairs",
    "ListForcedRemovals",
];

/// D29f, ADR-025 §H5 `sre-incident-response`: on-call plus these.
pub const SRE_INCIDENT_RESPONSE_EXTRA_RPCS: &[&str] = &["TriggerScrub", "RepairChunk"];

/// Whether `role` may call the `StorageAdminService` RPC named `rpc`.
/// A cluster admin may call every RPC; an SRE only those its table names,
/// so an RPC no table names (one added later included) is admin-only.
#[must_use]
pub fn role_may_call(role: kiseki_transport::roles::AdminRole, rpc: &str) -> bool {
    use kiseki_transport::roles::AdminRole;
    match role {
        AdminRole::ClusterAdmin => true,
        AdminRole::SreOnCall => SRE_ON_CALL_RPCS.contains(&rpc),
        AdminRole::SreIncidentResponse => {
            SRE_ON_CALL_RPCS.contains(&rpc) || SRE_INCIDENT_RESPONSE_EXTRA_RPCS.contains(&rpc)
        }
    }
}

/// The fabric id in the caller's certificate, for an internal `rpc`. `None`: the
/// connection is not encrypted (D41).
fn fabric_caller<T>(req: &Request<T>, rpc: &str) -> Result<Option<String>, Status> {
    use kiseki_transport::roles::{unique_cluster_role_id, ROLE_FABRIC};
    use tonic::transport::server::{TcpConnectInfo, TlsConnectInfo};
    let tls = req.extensions().get::<TlsConnectInfo<TcpConnectInfo>>();
    if tls.is_none() {
        return Ok(None);
    }
    let leaf = peer_leaf(req)
        .ok_or_else(|| Status::permission_denied(format!("{rpc}: client certificate required")))?;
    let id = unique_cluster_role_id(&leaf, ROLE_FABRIC).ok_or_else(|| {
        let why = "the certificate names no unique fabric id";
        Status::permission_denied(format!("{rpc}: {why}"))
    })?;
    Ok(Some(id))
}

/// Which voter calls an internal `rpc`, by its fabric id. `None`: an unbound call, which
/// production refuses (D41). It is never this node.
fn admit_node(
    rpc: &str,
    fabric_id: Option<&str>,
    production: bool,
    voters: &[(u64, String)],
    self_id: u64,
) -> Result<Option<u64>, Status> {
    let denied = |why: String| Status::permission_denied(format!("{rpc}: {why}"));
    let Some(fabric_id) = fabric_id else {
        if production {
            return Err(denied(
                "a plaintext call is refused under the production profile (D41)".into(),
            ));
        }
        return Ok(None);
    };
    let caller =
        kiseki_transport::fabric_binding::bind_fabric_identity(fabric_id, voters, production)
            .map_err(|e| denied(e.to_string()))?;
    if caller == self_id {
        return Err(denied(
            "a forward may not be bound to the leader itself".into(),
        ));
    }
    Ok(Some(caller))
}

/// The internal question for signing keys (ADR-059 D2; ADR-025, 2026-12-27 amendment).
pub const REFRESH_PROVIDER_KEYS: &str = "RefreshProviderKeys";

/// The internal change of a bucket's policy (ADR-059 D9; ADR-025, 2026-12-27 amendment).
pub const CHANGE_POLICY_FOR: &str = "ChangePolicyFor";

/// The internal questions of a forced removal (ADR-047 R3-13; ADR-025, 2026-12-28
/// amendment).
pub const MISSING_VOTERS: &str = "MissingVoters";
/// See [`MISSING_VOTERS`].
pub const FORCED_REMOVAL_HOLDS: &str = "ForcedRemovalHolds";

/// The internal node-to-node RPC (ADR-025, 2026-12-15 amendment).
pub const SUBMIT_CONTROL_COMMAND: &str = "SubmitControlCommand";

/// The internal audit forward (ADR-025, 2026-12-20 amendment; D38b S3d).
pub const FORWARD_AUDIT_EVENT: &str = "ForwardAuditEvent";

/// The records of operations (ADR-025, 2026-12-28 amendment).
pub const OPERATION_RECORDS: &str = "OperationRecords";

/// What a keyserver asks before it destroys a tenant's keys (ADR-025,
/// 2026-12-29 amendment).
pub const TENANT_RETENTION: &str = "TenantRetention";

/// ADR-025 §"Authorization model" and §H5 (D29f): who may call `rpc`.
/// Returns the identity to record.
///
/// # Errors
/// `PermissionDenied` without a client certificate, without exactly one
/// role OU, or for an RPC outside the role's table.
pub fn authorize(leaf: Option<&[u8]>, rpc: &str) -> Result<String, Status> {
    use kiseki_transport::roles::AdminRole;
    let leaf = leaf.ok_or_else(|| {
        Status::permission_denied("StorageAdminService: client certificate required")
    })?;
    if rpc == TENANT_RETENTION {
        use kiseki_transport::roles::{unique_cluster_role_id, ROLE_KEYSERVER};
        let id = unique_cluster_role_id(leaf, ROLE_KEYSERVER).ok_or_else(|| {
            Status::permission_denied(
                "StorageAdminService: TenantRetention admits keyserver certificates only",
            )
        })?;
        return Ok(format!("keyserver {id}"));
    }
    // ADR-025, 2026-12-15 amendment: the internal node-to-node RPC admits
    // fabric node certificates only, and no operator role. Before
    // 2026-12-19 this guard admitted admin OUs for it and refused nodes,
    // so forwarding to a leader could not work under TLS.
    if [
        SUBMIT_CONTROL_COMMAND,
        REFRESH_PROVIDER_KEYS,
        CHANGE_POLICY_FOR,
        MISSING_VOTERS,
        FORCED_REMOVAL_HOLDS,
        FORWARD_AUDIT_EVENT,
        OPERATION_RECORDS,
    ]
    .contains(&rpc)
    {
        // ADR-025, 2026-12-22 amendment: a keyserver records its key events
        // here. The handler decides which events, and refuses a
        // certificate that names both roles.
        if rpc == FORWARD_AUDIT_EVENT {
            use kiseki_transport::roles::{unique_cluster_role_id, ROLE_KEYSERVER};
            if let Some(id) = unique_cluster_role_id(leaf, ROLE_KEYSERVER) {
                return Ok(format!("keyserver {id}"));
            }
        }
        return kiseki_chunk_cluster::verify_fabric_san(leaf)
            .map(|node| format!("fabric node {node}"))
            .map_err(|_| {
                Status::permission_denied(format!(
                    "StorageAdminService: {rpc} admits fabric node certificates only"
                ))
            });
    }
    let (role, id) = kiseki_transport::roles::admin_role(leaf).ok_or_else(|| {
        Status::permission_denied(
            "StorageAdminService: a certificate with exactly one of the OUs admin, \
             sre-on-call, sre-incident-response is required",
        )
    })?;
    if !role_may_call(role, rpc) {
        return Err(Status::permission_denied(format!(
            "StorageAdminService: role {} may not call {rpc}",
            role.ou()
        )));
    }
    Ok(match role {
        AdminRole::ClusterAdmin => id,
        _ => format!("{id} ({})", role.ou()),
    })
}

/// [`authorize`] in front of `StorageAdminService`, installed whenever
/// TLS is configured. It reads the RPC from the request path, which a
/// tonic interceptor never sees, so one closed table decides per RPC.
/// Before D29f the check was an interceptor admitting OU=admin only, and
/// before 2026-12-17 there was none: any certificate the cluster CA
/// signed, a tenant's included, could drain nodes or change tuning.
///
/// The same guard fronts `LogService` and `AdminService` with their own
/// checks ([`authorize_log_service`], [`authorize_admin_service`]),
/// through [`Self::guarding`].
#[derive(Clone)]
pub struct StorageAdminAuthz<S> {
    inner: S,
    check: CertCheck,
}

/// A per-RPC certificate check: the leaf certificate (if any) and the
/// RPC name in, the identity to record or a refusal out.
pub type CertCheck = fn(Option<&[u8]>, &str) -> Result<String, Status>;

impl<S> StorageAdminAuthz<S> {
    /// Guard `inner` with the `StorageAdminService` table ([`authorize`]).
    pub fn new(inner: S) -> Self {
        Self::guarding(inner, authorize)
    }

    /// Guard `inner` with `check`.
    pub fn guarding(inner: S, check: CertCheck) -> Self {
        Self { inner, check }
    }
}

/// `LogService` is node-internal: the gateway's append forwarder is its
/// production caller (`kiseki-gateway/src/native/append_forwarder.rs`).
/// Under TLS only a fabric node certificate may call any of its RPCs.
/// Before 2026-12-20 nothing checked (D-ADV-1): a tenant workload's
/// certificate could put any shard into maintenance or decrement another
/// tenant's chunk refcount.
///
/// # Errors
/// `PermissionDenied` without a certificate or without a fabric SAN.
pub fn authorize_log_service(leaf: Option<&[u8]>, rpc: &str) -> Result<String, Status> {
    let leaf =
        leaf.ok_or_else(|| Status::permission_denied("LogService: client certificate required"))?;
    kiseki_chunk_cluster::verify_fabric_san(leaf)
        .map(|node| format!("fabric node {node}"))
        .map_err(|_| {
            Status::permission_denied(format!(
                "LogService: {rpc} admits fabric node certificates only"
            ))
        })
}

/// The storage node's own `KeyManagerService` applies the role table the
/// keyserver's delivering handler applies (`kiseki-keymanager/src/grpc.rs`,
/// ADR-007 amendment): `FetchMasterKey` admits a fabric node,
/// `CurrentEpoch` and `Health` a keyserver too. An RPC outside the table is
/// refused, `RotateSystemKey` among them: only the keyserver rotates, for a
/// cluster admin. Before 2026-12-20 the node's instance
/// checked nothing (`delivering: false`), so a tenant certificate could
/// rotate the node's system key.
///
/// # Errors
/// `PermissionDenied` without a certificate, without the role, or for an
/// RPC outside the table.
pub fn authorize_key_service(leaf: Option<&[u8]>, rpc: &str) -> Result<String, Status> {
    use kiseki_transport::roles::{unique_cluster_role_id, ROLE_FABRIC, ROLE_KEYSERVER};
    let leaf = leaf.ok_or_else(|| {
        Status::permission_denied("KeyManagerService: client certificate required")
    })?;
    let roles: &[&str] = match rpc {
        "FetchMasterKey" => &[ROLE_FABRIC],
        "CurrentEpoch" | "Health" => &[ROLE_FABRIC, ROLE_KEYSERVER],
        _ => &[],
    };
    roles
        .iter()
        .find_map(|role| unique_cluster_role_id(leaf, role).map(|id| format!("{role} {id}")))
        .ok_or_else(|| {
            Status::permission_denied(format!(
                "KeyManagerService: {rpc} admits only {roles:?} certificates"
            ))
        })
}

/// `AdminService` (snapshot create and restore) is a cluster admin's.
/// Before 2026-12-20 neither RPC checked the caller.
///
/// # Errors
/// `PermissionDenied` without a certificate carrying exactly the admin OU.
pub fn authorize_admin_service(leaf: Option<&[u8]>, rpc: &str) -> Result<String, Status> {
    use kiseki_transport::roles::AdminRole;
    let leaf =
        leaf.ok_or_else(|| Status::permission_denied("AdminService: client certificate required"))?;
    match kiseki_transport::roles::admin_role(leaf) {
        Some((AdminRole::ClusterAdmin, id)) => Ok(id),
        _ => Err(Status::permission_denied(format!(
            "AdminService: {rpc} requires a cluster-admin certificate (OU=admin)"
        ))),
    }
}

impl<S: tonic::server::NamedService> tonic::server::NamedService for StorageAdminAuthz<S> {
    const NAME: &'static str = S::NAME;
}

impl<S, B> tonic::codegen::Service<tonic::codegen::http::Request<B>> for StorageAdminAuthz<S>
where
    S: tonic::codegen::Service<
            tonic::codegen::http::Request<B>,
            Response = tonic::codegen::http::Response<tonic::body::Body>,
            Error = std::convert::Infallible,
        > + Send
        + 'static,
    S::Future: Send + 'static,
    B: Send + 'static,
{
    type Response = tonic::codegen::http::Response<tonic::body::Body>;
    type Error = std::convert::Infallible;
    type Future =
        Pin<Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), std::convert::Infallible>> {
        self.inner.poll_ready(cx)
    }

    fn call(
        &mut self,
        mut req: tonic::codegen::http::Request<B>,
    ) -> <Self as tonic::codegen::Service<tonic::codegen::http::Request<B>>>::Future {
        let rpc = req.uri().path().rsplit('/').next().unwrap_or("").to_owned();
        let leaf = req
            .extensions()
            .get::<tonic::transport::server::TlsConnectInfo<tonic::transport::server::TcpConnectInfo>>()
            .and_then(tonic::transport::server::TlsConnectInfo::peer_certs)
            .and_then(|certs| certs.first().map(|c| c.as_ref().to_vec()));
        match (self.check)(leaf.as_deref(), &rpc) {
            Ok(id) => {
                req.extensions_mut().insert(AdminIdentity(id));
                Box::pin(self.inner.call(req))
            }
            Err(status) => Box::pin(async move { Ok(status.into_http()) }),
        }
    }
}

/// `ControlService`'s role, from the client certificate (ADR-025
/// §"Authorization model"): the admin OU is a cluster admin; a tenant
/// admin's certificate (the tenant SAN plus `OU=tenant-admin`, D26a-ii) is
/// tenant-level; anything else, a tenant workload's included, is unknown.
#[must_use]
pub fn control_role_for(leaf: Option<&[u8]>) -> kiseki_control::grpc::authz::CallerRole {
    use kiseki_control::grpc::authz::CallerRole;
    use kiseki_transport::roles::{admin_role, tenant_admin_identity, AdminRole};
    let Some(cert) = leaf else {
        return CallerRole::Unknown;
    };
    match admin_role(cert) {
        Some((AdminRole::ClusterAdmin, _)) => CallerRole::ClusterAdmin,
        Some((AdminRole::SreOnCall | AdminRole::SreIncidentResponse, _)) => CallerRole::Sre,
        // Before 2026-12-19 every other certificate (an SRE's, a node's,
        // any workload's) was `TenantAdmin` of nothing in particular, and
        // the tenant methods checked no role at all. Since D26a-ii only a
        // tenant admin's certificate is; a workload's is not.
        None => tenant_admin_identity(cert).map_or(CallerRole::Unknown, CallerRole::Tenant),
    }
}

/// Who a caller that may change something is, for the audit log (I-A7). A
/// tenant's admin is named with its tenant: two tenants may use one name.
fn control_identity_for(
    cert: &[u8],
    role: kiseki_control::grpc::authz::CallerRole,
) -> Option<String> {
    use kiseki_control::grpc::authz::CallerRole;
    match role {
        CallerRole::ClusterAdmin => kiseki_transport::roles::admin_identity(cert),
        CallerRole::Tenant(_) => kiseki_transport::roles::tenant_admin_name(cert),
        CallerRole::Sre | CallerRole::Unknown => None,
    }
}

/// With TLS: put the certificate's role into the request for
/// `ControlService`'s per-method checks. Replaces a client-set
/// `x-kiseki-role` header that nothing set, whose absence meant admin.
///
/// # Errors
/// Never; a request without a certificate is marked `Unknown` and the
/// admin-only methods refuse it.
#[allow(
    clippy::unnecessary_wraps,
    reason = "tonic's interceptor signature returns Result"
)]
pub fn control_tls_interceptor(mut req: Request<()>) -> Result<Request<()>, Status> {
    let leaf = req
        .extensions()
        .get::<tonic::transport::server::TlsConnectInfo<tonic::transport::server::TcpConnectInfo>>()
        .and_then(tonic::transport::server::TlsConnectInfo::peer_certs)
        .and_then(|certs| certs.first().map(|c| c.as_ref().to_vec()));
    let role = control_role_for(leaf.as_deref());
    req.extensions_mut()
        .insert(kiseki_control::grpc::authz::AuthenticatedRole(role));
    if let Some(id) = leaf.and_then(|c| control_identity_for(&c, role)) {
        req.extensions_mut()
            .insert(kiseki_control::grpc::authz::AuthenticatedIdentity(id));
    }
    Ok(req)
}

/// Without TLS (the development profile) there is no certificate to read,
/// so the server marks every caller a cluster admin explicitly, as
/// `StorageAdminService` runs unchecked there. This is the server's
/// choice, not a default a client can trigger on a TLS node.
///
/// # Errors
/// Never.
#[allow(
    clippy::unnecessary_wraps,
    reason = "tonic's interceptor signature returns Result"
)]
pub fn control_plaintext_interceptor(mut req: Request<()>) -> Result<Request<()>, Status> {
    req.extensions_mut()
        .insert(kiseki_control::grpc::authz::AuthenticatedRole(
            kiseki_control::grpc::authz::CallerRole::ClusterAdmin,
        ));
    Ok(req)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role_cert(cn: &str, ou: &str) -> Vec<u8> {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, cn);
        params
            .distinguished_name
            .push(rcgen::DnType::OrganizationalUnitName, ou);
        let key = rcgen::KeyPair::generate().unwrap();
        params.self_signed(&key).unwrap().der().to_vec()
    }

    /// Every RPC `storage_admin.proto` declares for `StorageAdminService`.
    fn proto_rpcs() -> Vec<String> {
        let proto = include_str!("../../../specs/architecture/proto/kiseki/v1/storage_admin.proto");
        let service = proto
            .split("service StorageAdminService")
            .nth(1)
            .expect("StorageAdminService in storage_admin.proto");
        let body = &service[..service.find("\n}").expect("end of service")];
        body.split("rpc ")
            .skip(1)
            .map(|r| r.split('(').next().unwrap().trim().to_owned())
            .collect()
    }

    /// D29f: the SRE tables name only RPCs the service has, and match
    /// ADR-025 §H5 exactly; every other RPC is admin-only.
    #[test]
    fn sre_tables_name_only_rpcs_the_service_has() {
        use kiseki_transport::roles::AdminRole;
        let rpcs = proto_rpcs();
        assert!(rpcs.len() >= 27, "parsed {rpcs:?}");
        for r in SRE_ON_CALL_RPCS
            .iter()
            .chain(SRE_INCIDENT_RESPONSE_EXTRA_RPCS)
        {
            assert!(
                rpcs.iter().any(|p| p == r),
                "{r} is not a StorageAdminService RPC"
            );
        }
        for r in &rpcs {
            assert!(role_may_call(AdminRole::ClusterAdmin, r));
            let read_only = r.starts_with("List")
                || r.starts_with("Get")
                || r.ends_with("Status")
                || r == "DeviceHealth"
                || r == "IOStats";
            assert_eq!(
                role_may_call(AdminRole::SreOnCall, r),
                read_only,
                "ADR-025 §H5 on-call: {r}"
            );
            assert_eq!(
                role_may_call(AdminRole::SreIncidentResponse, r),
                read_only || r == "TriggerScrub" || r == "RepairChunk",
                "ADR-025 §H5 incident response: {r}"
            );
        }
        assert!(!role_may_call(AdminRole::SreIncidentResponse, "AddedLater"));
    }

    /// D29f: `authorize` admits each role on its table only, records the
    /// role in an SRE's identity, and refuses tenants and no certificate.
    #[test]
    fn authorize_admits_each_role_on_its_table_only() {
        let admin = role_cert("ops-alice", "admin");
        let on_call = role_cert("sam", "sre-on-call");
        let incident = role_cert("ira", "sre-incident-response");
        let tenant = role_cert("t", "00000000-0000-0000-0000-000000000001");
        assert_eq!(
            authorize(Some(&admin), "SetTuningParams").unwrap(),
            "CN=ops-alice"
        );
        assert_eq!(
            authorize(Some(&on_call), "ClusterStatus").unwrap(),
            "CN=sam (sre-on-call)"
        );
        assert_eq!(
            authorize(Some(&incident), "TriggerScrub").unwrap(),
            "CN=ira (sre-incident-response)"
        );
        for (cert, rpc) in [
            (&on_call, "TriggerScrub"),
            (&on_call, "SetTuningParams"),
            (&incident, "SetTuningParams"),
            (&incident, "SplitShard"),
            (&tenant, "ClusterStatus"),
        ] {
            assert_eq!(
                authorize(Some(cert), rpc).unwrap_err().code(),
                Code::PermissionDenied,
                "{rpc}"
            );
        }
        assert_eq!(
            authorize(None, "ClusterStatus").unwrap_err().code(),
            Code::PermissionDenied
        );
    }

    fn fabric_cert(id: &str) -> Vec<u8> {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.subject_alt_names = vec![rcgen::SanType::URI(
            rcgen::string::Ia5String::try_from(format!("spiffe://cluster/fabric/{id}")).unwrap(),
        )];
        let key = rcgen::KeyPair::generate().unwrap();
        params.self_signed(&key).unwrap().der().to_vec()
    }

    fn tenant_cert() -> Vec<u8> {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.subject_alt_names = vec![rcgen::SanType::URI(
            rcgen::string::Ia5String::try_from(format!(
                "spiffe://cluster/org/{}",
                uuid::Uuid::from_u128(42)
            ))
            .unwrap(),
        )];
        let key = rcgen::KeyPair::generate().unwrap();
        params.self_signed(&key).unwrap().der().to_vec()
    }

    /// Escalation 2026-12-20 (D-ADV-1): `LogService` is node-internal.
    /// Under TLS only a fabric node certificate may call it. Before the
    /// fix any cluster-CA certificate, a tenant workload's included, could
    /// put a shard in maintenance or decrement another tenant's chunk.
    #[test]
    fn log_service_admits_fabric_nodes_only() {
        let node = fabric_cert("node-2");
        assert_eq!(
            authorize_log_service(Some(&node), "DecrementChunkRefcount").unwrap(),
            "fabric node node-2"
        );
        for (who, cert) in [
            ("tenant", Some(tenant_cert())),
            ("admin", Some(role_cert("ops-alice", "admin"))),
            ("none", None),
        ] {
            for rpc in [
                "SetMaintenance",
                "DecrementChunkRefcount",
                "AppendDelta",
                "ReadDeltas",
            ] {
                assert_eq!(
                    authorize_log_service(cert.as_deref(), rpc)
                        .unwrap_err()
                        .code(),
                    Code::PermissionDenied,
                    "{who} reached LogService.{rpc}"
                );
            }
        }
    }

    /// `StorageAdminAuthz::new` keeps the `StorageAdminService` table
    /// (adversary finding 2): a fabric node may forward
    /// `SubmitControlCommand` through it, which no other check admits.
    #[tokio::test]
    async fn new_guards_with_the_storage_admin_table() {
        use tonic::codegen::Service as _;
        let inner = tower::service_fn(|_req: tonic::codegen::http::Request<()>| async {
            Ok::<_, std::convert::Infallible>(tonic::codegen::http::Response::new(
                tonic::body::Body::empty(),
            ))
        });
        let guard = StorageAdminAuthz::new(inner);
        let node = fabric_cert("node-2");
        assert!((guard.check)(Some(&node), SUBMIT_CONTROL_COMMAND).is_ok());
        let sre = role_cert("bob", "sre-on-call");
        assert!((guard.check)(Some(&sre), "ClusterStatus").is_ok());
        let mut guard = guard;
        let req = tonic::codegen::http::Request::builder()
            .uri("/kiseki.v1.StorageAdminService/ClusterStatus")
            .body(())
            .unwrap();
        let resp = guard.call(req).await.unwrap();
        assert_eq!(
            tonic::Status::from_header_map(resp.headers()).map(|s| s.code()),
            Some(Code::PermissionDenied)
        );
    }

    /// Escalation 2026-12-20, adversary finding 1: the storage node's own
    /// `KeyManagerService` applies the keyserver's role table (ADR-007
    /// amendment). Before the fix a tenant certificate could call
    /// `RotateSystemKey` on the data port and mint epochs without bound.
    #[test]
    fn key_service_applies_the_keyserver_role_table() {
        let node = fabric_cert("node-2");
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.subject_alt_names = vec![rcgen::SanType::URI(
            rcgen::string::Ia5String::try_from("spiffe://cluster/keyserver/ks-1").unwrap(),
        )];
        let key = rcgen::KeyPair::generate().unwrap();
        let keyserver = params.self_signed(&key).unwrap().der().to_vec();
        for rpc in ["Health", "CurrentEpoch", "FetchMasterKey"] {
            assert!(authorize_key_service(Some(&node), rpc).is_ok(), "{rpc}");
        }
        assert!(authorize_key_service(Some(&keyserver), "RotateSystemKey").is_err());
        assert!(authorize_key_service(Some(&keyserver), "CurrentEpoch").is_ok());
        assert_eq!(
            authorize_key_service(Some(&node), "RotateSystemKey")
                .unwrap_err()
                .code(),
            Code::PermissionDenied,
            "a node rotated the system key"
        );
        for (who, cert) in [
            ("tenant", Some(tenant_cert())),
            ("admin", Some(role_cert("ops-alice", "admin"))),
            ("none", None),
        ] {
            for rpc in ["RotateSystemKey", "CurrentEpoch", "Health", "Unknown"] {
                assert_eq!(
                    authorize_key_service(cert.as_deref(), rpc)
                        .unwrap_err()
                        .code(),
                    Code::PermissionDenied,
                    "{who} reached KeyManagerService.{rpc}"
                );
            }
        }
        assert_eq!(
            authorize_key_service(Some(&node), "SomethingNew")
                .unwrap_err()
                .code(),
            Code::PermissionDenied,
            "an RPC outside the table is open"
        );
    }

    /// Escalation 2026-12-20: `AdminService` snapshots are a cluster
    /// admin's. Before the fix `RestoreSnapshot` checked nothing.
    #[test]
    fn admin_service_admits_cluster_admins_only() {
        assert_eq!(
            authorize_admin_service(Some(&role_cert("ops-alice", "admin")), "RestoreSnapshot")
                .unwrap(),
            "CN=ops-alice"
        );
        for (who, cert) in [
            ("tenant", Some(tenant_cert())),
            ("sre", Some(role_cert("bob", "sre-incident-response"))),
            ("fabric node", Some(fabric_cert("node-2"))),
            ("none", None),
        ] {
            for rpc in ["CreateSnapshot", "RestoreSnapshot"] {
                assert_eq!(
                    authorize_admin_service(cert.as_deref(), rpc)
                        .unwrap_err()
                        .code(),
                    Code::PermissionDenied,
                    "{who} reached AdminService.{rpc}"
                );
            }
        }
    }

    /// The guard applies the check it was built with: a request with no
    /// TLS peer certificate is refused by the log-service check without
    /// reaching the inner service.
    #[tokio::test]
    async fn the_guard_applies_its_own_check() {
        use tonic::codegen::Service as _;
        let reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&reached);
        let inner = tower::service_fn(move |_req: tonic::codegen::http::Request<()>| {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            async {
                Ok::<_, std::convert::Infallible>(tonic::codegen::http::Response::new(
                    tonic::body::Body::empty(),
                ))
            }
        });
        let mut guard = StorageAdminAuthz::guarding(inner, authorize_log_service);
        let req = tonic::codegen::http::Request::builder()
            .uri("/kiseki.v1.LogService/SetMaintenance")
            .body(())
            .unwrap();
        let resp = guard.call(req).await.unwrap();
        let status = tonic::Status::from_header_map(resp.headers()).expect("a grpc-status");
        assert_eq!(status.code(), Code::PermissionDenied);
        assert!(
            !reached.load(std::sync::atomic::Ordering::SeqCst),
            "the inner service ran"
        );

        // A check that admits lets the request through: the guard uses the
        // check it was given, not the StorageAdminService table.
        let flag = std::sync::Arc::clone(&reached);
        let inner = tower::service_fn(move |_req: tonic::codegen::http::Request<()>| {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            async {
                Ok::<_, std::convert::Infallible>(tonic::codegen::http::Response::new(
                    tonic::body::Body::empty(),
                ))
            }
        });
        let mut open = StorageAdminAuthz::guarding(inner, |_, _| Ok("anyone".to_owned()));
        let req = tonic::codegen::http::Request::builder()
            .uri("/kiseki.v1.LogService/SetMaintenance")
            .body(())
            .unwrap();
        let _ = open.call(req).await.unwrap();
        assert!(
            reached.load(std::sync::atomic::Ordering::SeqCst),
            "the guard ignored its check"
        );
    }

    /// ADR-025, 2026-12-15 amendment: `SubmitControlCommand` admits a
    /// fabric node certificate and nothing else, and a fabric certificate
    /// opens no other RPC. Before 2026-12-19 the guard required an admin
    /// OU, so a node forwarding to the control-plane leader under TLS was
    /// refused.
    #[test]
    fn submit_control_command_admits_fabric_nodes_only() {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.subject_alt_names = vec![rcgen::SanType::URI(
            rcgen::string::Ia5String::try_from("spiffe://cluster/fabric/node-2").unwrap(),
        )];
        let key = rcgen::KeyPair::generate().unwrap();
        let node = params.self_signed(&key).unwrap().der().to_vec();
        let admin = role_cert("ops-alice", "admin");

        assert_eq!(
            authorize(Some(&node), SUBMIT_CONTROL_COMMAND).unwrap(),
            "fabric node node-2"
        );
        assert!(authorize(Some(&node), REFRESH_PROVIDER_KEYS).is_ok());
        assert!(authorize(Some(&node), CHANGE_POLICY_FOR).is_ok());
        assert!(authorize(Some(&node), MISSING_VOTERS).is_ok());
        assert!(authorize(Some(&node), FORCED_REMOVAL_HOLDS).is_ok());
        for (cert, rpc) in [
            (&admin, SUBMIT_CONTROL_COMMAND),
            (&admin, REFRESH_PROVIDER_KEYS),
            (&admin, CHANGE_POLICY_FOR),
            (&admin, MISSING_VOTERS),
            (&admin, FORCED_REMOVAL_HOLDS),
            (&node, "ProposeForcedRemoval"),
            (&node, "AnswerForcedRemoval"),
            (
                &role_cert("ops-carol", "sre-on-call"),
                "ProposeForcedRemoval",
            ),
            (
                &role_cert("ops-carol", "sre-incident-response"),
                "AnswerForcedRemoval",
            ),
            (&node, "DrainNode"),
            (&node, "ClusterStatus"),
        ] {
            assert_eq!(
                authorize(Some(cert), rpc).unwrap_err().code(),
                Code::PermissionDenied,
                "{rpc}"
            );
        }
        assert!(proto_rpcs().iter().any(|r| r == SUBMIT_CONTROL_COMMAND));
    }

    /// ADR-025, 2026-12-27 amendment: production takes no question for signing keys from a
    /// connection that shows no certificate, and a node that may not fetch says so.
    #[tokio::test]
    async fn refresh_provider_keys_is_for_nodes() {
        let ask = |tenant_id: &str| {
            let tenant_id = tenant_id.to_owned();
            Request::new(pb::RefreshProviderKeysRequest { tenant_id })
        };
        let tenant = uuid::Uuid::from_u128(1).to_string();
        let grpc = StorageAdminGrpc::for_tests().with_production_profile(true);
        let refused = grpc.refresh_provider_keys(ask(&tenant)).await.unwrap_err();
        assert_eq!(refused.code(), Code::PermissionDenied, "{refused}");
        let grpc = grpc.with_production_profile(false);
        let refused = grpc.refresh_provider_keys(ask("acme")).await.unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument, "{refused}");
        let refused = grpc.refresh_provider_keys(ask(&tenant)).await.unwrap_err();
        assert_eq!(refused.code(), Code::Unimplemented, "{refused}");
    }

    /// The same for a policy: whoever may ask says who the client is.
    #[tokio::test]
    async fn change_policy_for_is_for_nodes() {
        let ask = || Request::new(pb::ChangePolicyForRequest::default());
        let grpc = StorageAdminGrpc::for_tests().with_production_profile(true);
        let refused = grpc.change_policy_for(ask()).await.unwrap_err();
        assert_eq!(refused.code(), Code::PermissionDenied, "{refused}");
        let grpc = grpc.with_production_profile(false);
        let refused = grpc.change_policy_for(ask()).await.unwrap_err();
        assert_eq!(refused.code(), Code::Unimplemented, "{refused}");
    }

    /// ADR-047 R3-13: without TLS nobody can show who they are, so nobody asks or
    /// answers, whatever the profile. The questions between nodes are as the others.
    #[tokio::test]
    async fn a_forced_removal_takes_certificates() {
        let grpc = StorageAdminGrpc::for_tests().with_production_profile(false);
        let propose = Request::new(pb::ProposeForcedRemovalRequest::default());
        let refused = grpc.propose_forced_removal(propose).await.unwrap_err();
        assert_eq!(refused.code(), Code::PermissionDenied, "{refused}");
        let answer = Request::new(pb::AnswerForcedRemovalRequest::default());
        let refused = grpc.answer_forced_removal(answer).await.unwrap_err();
        assert_eq!(refused.code(), Code::PermissionDenied, "{refused}");
        for (production, code) in [(true, Code::PermissionDenied), (false, Code::Unimplemented)] {
            let grpc = StorageAdminGrpc::for_tests().with_production_profile(production);
            let missing = Request::new(pb::MissingVotersRequest::default());
            let refused = grpc.missing_voters(missing).await.unwrap_err();
            assert_eq!(refused.code(), code, "{refused}");
            let holds = Request::new(pb::ForcedRemovalHoldsRequest::default());
            let refused = grpc.forced_removal_holds(holds).await.unwrap_err();
            assert_eq!(refused.code(), code, "{refused}");
        }
    }

    /// ADR-025: only a certificate with the admin OU makes a
    /// `ControlService` cluster admin. An SRE OU makes an SRE. A canonical
    /// tenant SAN makes that tenant. Anything else, a bare OU included, is
    /// unknown: before D26a-ii it was "tenant admin" of no tenant.
    #[test]
    fn control_role_comes_from_the_certificate() {
        use kiseki_control::grpc::authz::CallerRole;
        let cert = |ou: Option<&str>, san: Option<&str>| {
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, "caller");
            if let Some(ou) = ou {
                params
                    .distinguished_name
                    .push(rcgen::DnType::OrganizationalUnitName, ou);
            }
            if let Some(san) = san {
                params.subject_alt_names = vec![rcgen::SanType::URI(
                    rcgen::string::Ia5String::try_from(san).unwrap(),
                )];
            }
            let key = rcgen::KeyPair::generate().unwrap();
            params.self_signed(&key).unwrap().der().to_vec()
        };
        let org = uuid::Uuid::from_u128(42);
        assert_eq!(
            control_role_for(Some(&cert(Some("admin"), None))),
            CallerRole::ClusterAdmin
        );
        assert_eq!(
            control_role_for(Some(&cert(Some("sre-on-call"), None))),
            CallerRole::Sre
        );
        assert_eq!(
            control_role_for(Some(&cert(
                Some("tenant-admin"),
                Some(&format!("spiffe://kiseki/tenant/{org}"))
            ))),
            CallerRole::Tenant(kiseki_common::ids::OrgId(org))
        );
        // I-A7: a record of what a tenant's admin does names it.
        let tenant = CallerRole::Tenant(kiseki_common::ids::OrgId(org));
        let san = format!("spiffe://kiseki/tenant/{org}");
        let who = |ou, role| control_identity_for(&cert(Some(ou), Some(&san)), role);
        assert_eq!(
            who("tenant-admin", tenant),
            Some(format!("tenant {org} admin CN=caller"))
        );
        assert_eq!(
            who("admin", CallerRole::ClusterAdmin).as_deref(),
            Some("CN=caller")
        );
        assert_eq!(who("sre-on-call", CallerRole::Sre), None);
        // D26a-ii: the same tenant SAN without the OU is a workload's.
        assert_eq!(
            control_role_for(Some(&cert(
                None,
                Some(&format!("spiffe://kiseki/tenant/{org}"))
            ))),
            CallerRole::Unknown
        );
        assert_eq!(
            control_role_for(Some(&cert(Some("tenant-x"), None))),
            CallerRole::Unknown
        );
        assert_eq!(
            control_role_for(Some(&cert(None, None))),
            CallerRole::Unknown
        );
        assert_eq!(control_role_for(None), CallerRole::Unknown);
    }
    use kiseki_chunk::pool::{AffinityPool, DeviceClass, DurabilityStrategy, PoolDevice};
    use kiseki_chunk::store::ChunkStore;
    use kiseki_chunk::SyncBridge;
    use kiseki_chunk_cluster::repair_tracker::{RepairTracker, RepairTrigger};
    use kiseki_common::ids::ChunkId;
    use tonic::Code;

    /// Build a `StorageAdminGrpc` with a populated chunk store and
    /// 3-node cluster membership. Used by the W2 read-only tests.
    fn fixture_with_pools() -> (StorageAdminGrpc, Arc<RepairTracker>) {
        let store = ChunkStore::new();
        store.add_pool(AffinityPool {
            name: "fast-nvme".into(),
            durability: DurabilityStrategy::ErasureCoding {
                data_shards: 4,
                parity_shards: 2,
            },
            capacity_bytes: 10_000_000_000,
            used_bytes: 2_500_000_000,
            device_class: DeviceClass::NvmeSsd,
            devices: vec![
                PoolDevice {
                    id: "nvme-a".into(),
                    online: true,
                },
                PoolDevice {
                    id: "nvme-b".into(),
                    online: true,
                },
                PoolDevice {
                    id: "nvme-c".into(),
                    online: false,
                },
            ],
            requires_migration: false,
            ..Default::default()
        });
        store.add_pool(AffinityPool {
            name: "bulk-hdd".into(),
            durability: DurabilityStrategy::Replication { copies: 3 },
            capacity_bytes: 100_000_000_000,
            used_bytes: 90_000_000_000, // 90% — should land in capacity_state=critical
            device_class: DeviceClass::Hdd,
            devices: vec![PoolDevice {
                id: "hdd-x".into(),
                online: true,
            }],
            requires_migration: false,
            ..Default::default()
        });
        let async_store: Arc<dyn kiseki_chunk::AsyncChunkOps> = Arc::new(SyncBridge::new(store));
        let tracker = Arc::new(RepairTracker::new());
        let svc = StorageAdminGrpc::for_tests()
            .with_chunk_store(Arc::clone(&async_store))
            .with_cluster(vec![1, 2, 3], 1)
            .with_bootstrap_shard(ShardId(uuid::Uuid::from_u128(0xDEAD)))
            .with_repair_tracker(Arc::clone(&tracker));
        (svc, tracker)
    }

    fn fixture_empty() -> StorageAdminGrpc {
        StorageAdminGrpc::for_tests()
    }

    /// Post-W7 every RPC is implemented; this helper is kept on
    /// the test surface so future stubs can plug in without
    /// rewriting the assertion shape.
    #[allow(dead_code)]
    fn assert_unimplemented_with_workstream<T>(
        label: &str,
        workstream: &str,
        result: Result<tonic::Response<T>, tonic::Status>,
    ) {
        let err = result
            .map(|_| ())
            .err()
            .unwrap_or_else(|| panic!("{label}: should be Unimplemented, got Ok"));
        assert_eq!(
            err.code(),
            Code::Unimplemented,
            "{label}: code should be Unimplemented; got {err:?}",
        );
        let msg = err.message();
        assert!(
            msg.contains(workstream),
            "{label}: message should reference workstream {workstream}; got: {msg}",
        );
        assert!(
            msg.contains("ADR-025"),
            "{label}: message should reference ADR-025; got: {msg}",
        );
        assert!(
            msg.contains(label),
            "{label}: message should name the RPC; got: {msg}",
        );
    }

    // ====================================================================
    // W2 — read-only RPCs (real-impl tests)
    // ====================================================================

    #[tokio::test]
    async fn list_devices_returns_every_device_across_pools() {
        let (svc, _) = fixture_with_pools();
        let resp = svc
            .list_devices(Request::new(pb::ListDevicesRequest::default()))
            .await
            .expect("list_devices ok");
        let devices = resp.into_inner().devices;
        assert_eq!(devices.len(), 4, "3 nvme + 1 hdd = 4");
        // Per-device fields
        let nvme: Vec<_> = devices
            .iter()
            .filter(|d| d.pool_name == "fast-nvme")
            .collect();
        assert_eq!(nvme.len(), 3);
        assert!(nvme.iter().all(|d| d.device_class == "nvme_ssd"));
        // Per-device capacity = pool / device_count = 10G / 3 ≈ 3.33G
        assert!(nvme.iter().all(|d| d.capacity_bytes == 10_000_000_000 / 3));
        // Online state propagates: 2 of 3 nvme are online + the hdd.
        assert_eq!(
            devices.iter().filter(|d| d.online).count(),
            3,
            "2 online nvme + 1 online hdd",
        );
    }

    #[tokio::test]
    async fn list_devices_filters_by_pool() {
        let (svc, _) = fixture_with_pools();
        let resp = svc
            .list_devices(Request::new(pb::ListDevicesRequest {
                pool_name: "bulk-hdd".into(),
            }))
            .await
            .expect("list_devices ok");
        let devices = resp.into_inner().devices;
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].device_id, "hdd-x");
    }

    #[tokio::test]
    async fn get_device_finds_by_id() {
        let (svc, _) = fixture_with_pools();
        let resp = svc
            .get_device(Request::new(pb::GetDeviceRequest {
                device_id: "nvme-c".into(),
            }))
            .await
            .expect("get_device ok");
        let dev = resp.into_inner();
        assert_eq!(dev.device_id, "nvme-c");
        assert_eq!(dev.pool_name, "fast-nvme");
        assert!(!dev.online, "nvme-c is the offline one in the fixture");
    }

    #[tokio::test]
    async fn get_device_missing_returns_not_found() {
        let (svc, _) = fixture_with_pools();
        let err = svc
            .get_device(Request::new(pb::GetDeviceRequest {
                device_id: "no-such-device".into(),
            }))
            .await
            .expect_err("should be not_found");
        assert_eq!(err.code(), Code::NotFound);
    }

    #[tokio::test]
    async fn get_device_empty_id_returns_invalid_argument() {
        let (svc, _) = fixture_with_pools();
        let err = svc
            .get_device(Request::new(pb::GetDeviceRequest::default()))
            .await
            .expect_err("should be invalid_argument");
        assert_eq!(err.code(), Code::InvalidArgument);
    }

    #[tokio::test]
    async fn list_pools_returns_both_pools_with_correct_durability() {
        let (svc, _) = fixture_with_pools();
        let resp = svc
            .list_pools(Request::new(pb::ListPoolsRequest::default()))
            .await
            .expect("list_pools ok");
        let pools = resp.into_inner().pools;
        assert_eq!(pools.len(), 2);
        let nvme = pools
            .iter()
            .find(|p| p.pool_name == "fast-nvme")
            .expect("nvme");
        assert_eq!(nvme.durability_kind, "erasure_coding");
        assert_eq!(nvme.ec_data_shards, 4);
        assert_eq!(nvme.ec_parity_shards, 2);
        assert_eq!(nvme.replication_copies, 0);
        assert_eq!(nvme.device_count, 3);
        let hdd = pools
            .iter()
            .find(|p| p.pool_name == "bulk-hdd")
            .expect("hdd");
        assert_eq!(hdd.durability_kind, "replication");
        assert_eq!(hdd.replication_copies, 3);
        assert_eq!(hdd.ec_data_shards, 0);
        assert_eq!(hdd.ec_parity_shards, 0);
    }

    // ====================================================================
    // Leader-forwarding status preservation (GH #223/#237 boundary)
    // ====================================================================

    /// The leader's typed refusal must survive the forward: a
    /// downstream `FAILED_PRECONDITION` (e.g. `DeltaLogPruned`) stays
    /// `FAILED_PRECONDITION` at the originating node's boundary —
    /// blanket `Unavailable` rewrapping broke the #237 refusal
    /// scenario even though the refusal itself worked end-to-end.
    #[test]
    fn forwarded_failed_precondition_keeps_its_code() {
        let downstream = Status::failed_precondition(
            "delta log pruned: SplitShard on shard X refused (DeltaLogPruned)",
        );
        let s = forwarded_admin_status("SplitShard", 2, "127.0.0.1:7001", &downstream);
        assert_eq!(
            s.code(),
            Code::FailedPrecondition,
            "forwarded refusal must keep the downstream code; got {:?}: {}",
            s.code(),
            s.message(),
        );
        assert!(
            s.message().contains("pruned"),
            "downstream message preserved: {}",
            s.message(),
        );
        assert!(
            s.message().contains("forward to leader node-2"),
            "forwarding context retained: {}",
            s.message(),
        );
    }

    /// Other typed codes pass through unchanged too (the fix is
    /// code-agnostic, not a `FAILED_PRECONDITION` special case).
    #[test]
    fn forwarded_typed_codes_pass_through() {
        for code in [
            Code::NotFound,
            Code::InvalidArgument,
            Code::ResourceExhausted,
            Code::Unavailable,
        ] {
            let s = forwarded_admin_status(
                "MergeShards",
                3,
                "127.0.0.1:7002",
                &Status::new(code, "typed downstream error"),
            );
            assert_eq!(s.code(), code, "{code:?} must pass through the forward");
        }
    }

    /// Client-side transport faults (tonic surfaces them as `Unknown`
    /// — no gRPC status came back) are the one case that SHOULD map
    /// to `Unavailable`: retry-friendly, honest about the cause.
    #[test]
    fn forwarded_transport_fault_becomes_unavailable() {
        let s = forwarded_admin_status(
            "SplitShard",
            2,
            "127.0.0.1:7001",
            &Status::unknown("transport error: connection reset"),
        );
        assert_eq!(s.code(), Code::Unavailable);
        assert!(s.message().contains("transport error"));
    }

    #[tokio::test]
    async fn get_pool_finds_by_name() {
        let (svc, _) = fixture_with_pools();
        let resp = svc
            .get_pool(Request::new(pb::GetPoolRequest {
                pool_name: "fast-nvme".into(),
            }))
            .await
            .expect("get_pool ok");
        let pool = resp.into_inner();
        assert_eq!(pool.pool_name, "fast-nvme");
        assert_eq!(pool.capacity_bytes, 10_000_000_000);
        assert_eq!(pool.used_bytes, 2_500_000_000);
    }

    #[tokio::test]
    async fn get_pool_missing_returns_not_found() {
        let (svc, _) = fixture_with_pools();
        let err = svc
            .get_pool(Request::new(pb::GetPoolRequest {
                pool_name: "no-such-pool".into(),
            }))
            .await
            .expect_err("should be not_found");
        assert_eq!(err.code(), Code::NotFound);
    }

    #[tokio::test]
    async fn cluster_status_aggregates_across_pools_and_nodes() {
        let (svc, _) = fixture_with_pools();
        let resp = svc
            .cluster_status(Request::new(pb::ClusterStatusRequest::default()))
            .await
            .expect("cluster_status ok");
        let cs = resp.into_inner();
        assert_eq!(cs.node_count, 3);
        assert_eq!(cs.pool_count, 2);
        assert_eq!(cs.total_capacity_bytes, 110_000_000_000);
        assert_eq!(cs.used_capacity_bytes, 92_500_000_000);
        assert_eq!(cs.shard_count, 1, "single-shard until W5");
        assert_eq!(cs.leader_node, "node-1");
        assert!(!cs.maintenance_mode);
        assert_ne!(cs.sampled_at, "");
    }

    #[tokio::test]
    async fn cluster_status_without_chunk_store_is_failed_precondition() {
        let svc = fixture_empty();
        let err = svc
            .cluster_status(Request::new(pb::ClusterStatusRequest::default()))
            .await
            .expect_err("should fail_precondition");
        assert_eq!(err.code(), Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn pool_status_critical_when_above_85pct_fill() {
        let (svc, _) = fixture_with_pools();
        let resp = svc
            .pool_status(Request::new(pb::PoolStatusRequest {
                pool_name: "bulk-hdd".into(),
            }))
            .await
            .expect("pool_status ok");
        let ps = resp.into_inner();
        assert_eq!(
            ps.capacity_state, "critical",
            "90% > critical threshold of 85%"
        );
        let pool = ps.pool.expect("inner pool present");
        assert_eq!(pool.pool_name, "bulk-hdd");
        assert_eq!(ps.devices.len(), 1);
    }

    #[tokio::test]
    async fn pool_status_ok_when_under_warning_pct() {
        let (svc, _) = fixture_with_pools();
        let resp = svc
            .pool_status(Request::new(pb::PoolStatusRequest {
                pool_name: "fast-nvme".into(),
            }))
            .await
            .expect("pool_status ok");
        assert_eq!(
            resp.into_inner().capacity_state,
            "ok",
            "25% well below 70% warning"
        );
    }

    #[tokio::test]
    async fn list_shards_returns_bootstrap_shard() {
        let (svc, _) = fixture_with_pools();
        let resp = svc
            .list_shards(Request::new(pb::ListShardsRequest::default()))
            .await
            .expect("list_shards ok");
        let shards = resp.into_inner().shards;
        assert_eq!(shards.len(), 1);
        assert_eq!(shards[0].leader_node, "node-1");
        assert_eq!(shards[0].members, vec!["node-1", "node-2", "node-3"]);
    }

    #[tokio::test]
    async fn list_shards_filters_by_unknown_tenant_returns_empty() {
        let (svc, _) = fixture_with_pools();
        let resp = svc
            .list_shards(Request::new(pb::ListShardsRequest {
                tenant_id: uuid::Uuid::from_u128(99).to_string(),
            }))
            .await
            .expect("list_shards ok");
        assert_eq!(
            resp.into_inner().shards,
            [] as [kiseki_proto::v1::AdminShardInfo; 0]
        );
    }

    #[tokio::test]
    async fn get_shard_returns_bootstrap_when_id_matches() {
        let (svc, _) = fixture_with_pools();
        let id = uuid::Uuid::from_u128(0xDEAD).to_string();
        let resp = svc
            .get_shard(Request::new(pb::GetShardRequest {
                shard_id: id.clone(),
            }))
            .await
            .expect("get_shard ok");
        let shard = resp.into_inner();
        assert_eq!(shard.shard_id, id);
        assert_eq!(shard.members.len(), 3);
    }

    #[tokio::test]
    async fn get_shard_unknown_id_returns_not_found() {
        let (svc, _) = fixture_with_pools();
        let err = svc
            .get_shard(Request::new(pb::GetShardRequest {
                shard_id: uuid::Uuid::nil().to_string(),
            }))
            .await
            .expect_err("not_found");
        assert_eq!(err.code(), Code::NotFound);
    }

    #[tokio::test]
    async fn get_shard_empty_id_returns_invalid_argument() {
        let (svc, _) = fixture_with_pools();
        let err = svc
            .get_shard(Request::new(pb::GetShardRequest::default()))
            .await
            .expect_err("invalid_argument");
        assert_eq!(err.code(), Code::InvalidArgument);
    }

    #[tokio::test]
    async fn list_repairs_empty_when_no_records() {
        let (svc, _) = fixture_with_pools();
        let resp = svc
            .list_repairs(Request::new(pb::ListRepairsRequest::default()))
            .await
            .expect("list_repairs ok");
        assert_eq!(
            resp.into_inner().repairs,
            [] as [kiseki_proto::v1::RepairRecord; 0]
        );
    }

    #[tokio::test]
    async fn list_repairs_returns_recent_records_newest_first() {
        let (svc, tracker) = fixture_with_pools();
        for i in 1u8..=5 {
            tracker.start(RepairTrigger::Scrub, ChunkId([i; 32]), format!("scrub {i}"));
        }
        let resp = svc
            .list_repairs(Request::new(pb::ListRepairsRequest::default()))
            .await
            .expect("list_repairs ok");
        let repairs = resp.into_inner().repairs;
        assert_eq!(repairs.len(), 5);
        // Newest first → chunk 0x05 leads.
        assert!(repairs[0].chunk_id_hex.starts_with("0505"));
        assert_eq!(repairs[0].trigger, "scrub");
        assert_eq!(repairs[0].state, "in_progress");
    }

    #[tokio::test]
    async fn list_repairs_clamps_limit_to_1000() {
        let (svc, tracker) = fixture_with_pools();
        for i in 0u8..200 {
            tracker.start(RepairTrigger::Scrub, ChunkId([i; 32]), "");
        }
        let resp = svc
            .list_repairs(Request::new(pb::ListRepairsRequest { limit: 50 }))
            .await
            .expect("list_repairs ok");
        assert_eq!(resp.into_inner().repairs.len(), 50);

        let resp = svc
            .list_repairs(Request::new(pb::ListRepairsRequest { limit: 9999 }))
            .await
            .expect("list_repairs ok");
        // Stored: 200; default cap=1000; we stored less than cap.
        assert_eq!(resp.into_inner().repairs.len(), 200);
    }

    #[tokio::test]
    async fn list_repairs_without_tracker_is_empty_not_unimplemented() {
        let svc = fixture_empty();
        let resp = svc
            .list_repairs(Request::new(pb::ListRepairsRequest::default()))
            .await
            .expect("list_repairs ok");
        assert_eq!(
            resp.into_inner().repairs,
            [] as [kiseki_proto::v1::RepairRecord; 0]
        );
    }

    // ====================================================================
    // Pending workstreams — Unimplemented ledger
    // ====================================================================

    // -- W3 (TuningParams) — landed --

    /// Build a fixture with a wired in-memory tuning store.
    fn fixture_with_tuning() -> StorageAdminGrpc {
        StorageAdminGrpc::for_tests().with_tuning_store(crate::tuning::TuningStore::in_memory())
    }

    #[tokio::test]
    async fn get_tuning_params_returns_defaults_on_fresh_store() {
        let r = fixture_with_tuning()
            .get_tuning_params(Request::new(pb::GetTuningParamsRequest::default()))
            .await
            .expect("ok");
        let p = r.into_inner();
        // Spot-check 3 fields against ADR-025 defaults; the
        // tuning module's tests assert all 8.
        assert_eq!(p.compaction_rate_mb_s, 100);
        assert_eq!(p.scrub_interval_h, 168);
        assert_eq!(p.raft_snapshot_interval, 10_000);
    }

    #[tokio::test]
    async fn get_tuning_params_without_dep_returns_failed_precondition() {
        let r = fixture_empty()
            .get_tuning_params(Request::new(pb::GetTuningParamsRequest::default()))
            .await;
        let err = r.expect_err("must error");
        assert_eq!(err.code(), Code::FailedPrecondition);
    }

    /// I-D2: a device's removal is recorded with the admin once it took
    /// effect; removing an unknown device records nothing.
    #[tokio::test]
    async fn device_removal_is_audited_with_the_admin() {
        use kiseki_audit::store::{AuditLog, AuditOps, AuditQuery};
        let audit = Arc::new(AuditLog::new());
        let (grpc, _, _) = fixture_for_w5();
        let grpc = grpc.with_audit(Arc::clone(&audit) as Arc<dyn AuditOps + Send + Sync>);
        let remove = |id: &str| {
            let mut req = Request::new(pb::RemoveDeviceRequest {
                device_id: id.into(),
            });
            req.extensions_mut()
                .insert(AdminIdentity("CN=ops-alice".into()));
            req
        };
        grpc.remove_device(remove("dev-1")).await.expect("ok");
        assert!(grpc.remove_device(remove("dev-404")).await.is_err());
        let lines: Vec<(String, String)> = audit
            .query(&AuditQuery {
                tenant_id: None,
                from: kiseki_common::ids::SequenceNumber(0),
                limit: 100,
                event_type: None,
            })
            .iter()
            .map(|e| (e.actor.to_string(), e.description.to_string()))
            .collect();
        let alice = |d: &str| ("CN=ops-alice".to_owned(), d.to_owned());
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert_eq!(lines[0], alice("device dev-1: -> Removed: requested"));
        assert_eq!(lines[1], alice("device dev-1: -> Removed: applied"));
        assert_eq!(lines[2], alice("device dev-404: -> Removed: requested"));
        assert!(
            lines[3]
                .1
                .starts_with("device dev-404: -> Removed: refused: "),
            "I-D2: each attempted transition, with its admin and outcome: {lines:?}"
        );
    }

    /// I-T4c: a cluster admin's pool modification is recorded with the
    /// admin's identity before it is attempted, then with its outcome.
    #[tokio::test]
    async fn pool_modifications_are_audited_with_the_admin() {
        use kiseki_audit::store::{AuditLog, AuditOps, AuditQuery};
        let audit = Arc::new(AuditLog::new());
        let (grpc, _, _) = fixture_for_w5();
        let grpc = grpc.with_audit(Arc::clone(&audit) as Arc<dyn AuditOps + Send + Sync>);
        let thresholds = |warning| {
            let mut req = Request::new(pb::SetPoolThresholdsRequest {
                pool_name: "primary".into(),
                warning_threshold_pct: warning,
                critical_threshold_pct: 80,
                readonly_threshold_pct: 90,
                target_fill_pct: 75,
            });
            req.extensions_mut()
                .insert(AdminIdentity("CN=ops-alice".into()));
            req
        };
        grpc.set_pool_thresholds(thresholds(60)).await.expect("ok");
        assert!(grpc.set_pool_thresholds(thresholds(95)).await.is_err());
        let events = audit.query(&AuditQuery {
            tenant_id: None,
            from: kiseki_common::ids::SequenceNumber(0),
            limit: 100,
            event_type: None,
        });
        let lines: Vec<(String, String)> = events
            .iter()
            .map(|e| (e.actor.to_string(), e.description.to_string()))
            .collect();
        let ok = "SetPoolThresholds primary: warning 60% critical 80% readonly 90% target 75%";
        let refused = "SetPoolThresholds primary: warning 95% critical 80% readonly 90% target 75%";
        let alice = |d: String| ("CN=ops-alice".to_owned(), d);
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert_eq!(lines[0], alice(format!("{ok}: requested")));
        assert_eq!(lines[1], alice(format!("{ok}: applied")));
        assert_eq!(lines[2], alice(format!("{refused}: requested")));
        assert!(
            lines[3].1.starts_with(&format!("{refused}: refused: ")),
            "I-T4c: each attempt, with its admin and its outcome: {lines:?}"
        );
    }

    use kiseki_audit::testing::RefusingAudit;

    /// D29d(d), route (a), for I-A6: a tuning change the audit log cannot
    /// record is not made.
    #[tokio::test]
    async fn a_tuning_change_the_audit_log_cannot_record_is_not_made() {
        use kiseki_audit::store::AuditOps;
        let grpc = fixture_with_tuning()
            .with_audit(Arc::new(RefusingAudit) as Arc<dyn AuditOps + Send + Sync>);
        let mut p = crate::tuning::TuningParams::default().to_proto();
        p.gc_interval_s += 60;
        let mut req = Request::new(pb::SetTuningParamsRequest { params: Some(p) });
        req.extensions_mut()
            .insert(AdminIdentity("CN=ops-alice".into()));
        let err = grpc.set_tuning_params(req).await.expect_err("refused");
        assert_eq!(err.code(), tonic::Code::Unavailable);
        let now = grpc
            .get_tuning_params(Request::new(pb::GetTuningParamsRequest {}))
            .await
            .expect("get")
            .into_inner();
        assert_eq!(
            now.gc_interval_s,
            crate::tuning::TuningParams::default().gc_interval_s,
            "the unrecorded change took effect"
        );
    }

    /// D29d(d), route (a): the record is owed before the effect. When the
    /// audit log cannot take it, the pool change is not made.
    #[tokio::test]
    async fn a_pool_change_the_audit_log_cannot_record_is_not_made() {
        use kiseki_audit::store::AuditOps;
        let (grpc, _, _) = fixture_for_w5();
        let grpc = grpc.with_audit(Arc::new(RefusingAudit) as Arc<dyn AuditOps + Send + Sync>);
        let mut req = Request::new(pb::SetPoolThresholdsRequest {
            pool_name: "primary".into(),
            warning_threshold_pct: 61,
            critical_threshold_pct: 80,
            readonly_threshold_pct: 90,
            target_fill_pct: 75,
        });
        req.extensions_mut()
            .insert(AdminIdentity("CN=ops-alice".into()));
        let err = grpc.set_pool_thresholds(req).await.expect_err("refused");
        assert_eq!(err.code(), tonic::Code::Unavailable);
        let deps = grpc.pool_mutations.as_ref().expect("deps");
        assert_ne!(
            deps.thresholds.get("primary").and_then(|t| t.warning_pct),
            Some(61),
            "the unrecorded change took effect"
        );
    }

    #[tokio::test]
    async fn set_tuning_params_audits_each_changed_parameter() {
        use kiseki_audit::store::{AuditLog, AuditOps, AuditQuery};
        let audit = Arc::new(AuditLog::new());
        let grpc =
            fixture_with_tuning().with_audit(Arc::clone(&audit) as Arc<dyn AuditOps + Send + Sync>);
        let mut p = crate::tuning::TuningParams::default().to_proto();
        p.gc_interval_s += 60;
        p.scrub_interval_h += 24;
        let mut req = Request::new(pb::SetTuningParamsRequest { params: Some(p) });
        req.extensions_mut()
            .insert(AdminIdentity("CN=ops-alice".into()));
        grpc.set_tuning_params(req).await.expect("ok");
        let events = audit.query(&AuditQuery {
            tenant_id: None,
            from: kiseki_common::ids::SequenceNumber(0),
            limit: 100,
            event_type: None,
        });
        let lines: Vec<(String, String)> = events
            .iter()
            .map(|e| (e.actor.to_string(), e.description.to_string()))
            .collect();
        let d = crate::tuning::TuningParams::default();
        assert_eq!(
            lines,
            vec![
                (
                    "CN=ops-alice".to_owned(),
                    format!(
                        "SetTuningParams gc_interval_s: {} -> {}: requested",
                        d.gc_interval_s,
                        d.gc_interval_s + 60
                    )
                ),
                (
                    "CN=ops-alice".to_owned(),
                    format!(
                        "SetTuningParams scrub_interval_h: {} -> {}: requested",
                        d.scrub_interval_h,
                        d.scrub_interval_h + 24
                    )
                ),
                (
                    "CN=ops-alice".to_owned(),
                    format!(
                        "SetTuningParams gc_interval_s: {} -> {}: applied",
                        d.gc_interval_s,
                        d.gc_interval_s + 60
                    )
                ),
                (
                    "CN=ops-alice".to_owned(),
                    format!(
                        "SetTuningParams scrub_interval_h: {} -> {}: applied",
                        d.scrub_interval_h,
                        d.scrub_interval_h + 24
                    )
                ),
            ],
            "I-A6: each changed parameter, with old and new value and the admin"
        );
        assert!(
            events
                .iter()
                .all(|e| e.timestamp.wall.millis_since_epoch > 0),
            "no timestamp"
        );
    }

    #[tokio::test]
    async fn set_tuning_params_round_trips_through_get() {
        let grpc = fixture_with_tuning();
        let new_params = pb::TuningParams {
            compaction_rate_mb_s: 250,
            gc_interval_s: 600,
            rebalance_rate_mb_s: 100,
            scrub_interval_h: 48,
            max_concurrent_repairs: 8,
            stream_proc_poll_ms: 50,
            inline_threshold_bytes: 8192,
            raft_snapshot_interval: 25_000,
        };
        grpc.set_tuning_params(Request::new(pb::SetTuningParamsRequest {
            params: Some(new_params),
        }))
        .await
        .expect("ok");
        let g = grpc
            .get_tuning_params(Request::new(pb::GetTuningParamsRequest::default()))
            .await
            .expect("ok")
            .into_inner();
        assert_eq!(g, new_params);
    }

    #[tokio::test]
    async fn set_tuning_params_rejects_out_of_range_with_invalid_argument() {
        let grpc = fixture_with_tuning();
        let bad = pb::TuningParams {
            compaction_rate_mb_s: 5, // min 10
            ..pb::TuningParams::default()
        };
        let r = grpc
            .set_tuning_params(Request::new(pb::SetTuningParamsRequest {
                params: Some(bad),
            }))
            .await;
        let err = r.expect_err("must reject");
        assert_eq!(err.code(), Code::InvalidArgument);
        assert!(err.message().contains("compaction_rate_mb_s"));
    }

    #[tokio::test]
    async fn set_tuning_params_without_params_returns_invalid_argument() {
        let grpc = fixture_with_tuning();
        let r = grpc
            .set_tuning_params(Request::new(pb::SetTuningParamsRequest { params: None }))
            .await;
        let err = r.expect_err("must reject");
        assert_eq!(err.code(), Code::InvalidArgument);
    }

    #[tokio::test]
    async fn set_tuning_params_without_dep_returns_failed_precondition() {
        let r = fixture_empty()
            .set_tuning_params(Request::new(pb::SetTuningParamsRequest {
                params: Some(pb::TuningParams::default()),
            }))
            .await;
        let err = r.expect_err("must error");
        assert_eq!(err.code(), Code::FailedPrecondition);
    }

    /// Cardinality cross-check: every default-valued protobuf
    /// field is treated as "out of range" (most have lower bounds
    /// > 0). This catches the bug where a client forgets to
    /// populate one field and gets silent zero-init behavior.
    #[tokio::test]
    async fn set_tuning_params_rejects_unset_proto_default() {
        let grpc = fixture_with_tuning();
        let r = grpc
            .set_tuning_params(Request::new(pb::SetTuningParamsRequest {
                params: Some(pb::TuningParams::default()),
            }))
            .await;
        let err = r.expect_err("zero-init should reject");
        assert_eq!(err.code(), Code::InvalidArgument);
    }

    // -- W4 (Simple mutations) — landed --

    fn fixture_with_maintenance() -> (StorageAdminGrpc, Arc<MaintenanceMode>) {
        let m = Arc::new(MaintenanceMode::new());
        let grpc = StorageAdminGrpc::for_tests()
            .with_bootstrap_shard(ShardId(uuid::Uuid::from_u128(99)))
            .with_maintenance(Arc::clone(&m));
        (grpc, m)
    }

    fn fixture_with_evacuations() -> (StorageAdminGrpc, Arc<EvacuationRegistry>) {
        let r = Arc::new(EvacuationRegistry::new());
        let grpc = StorageAdminGrpc::for_tests().with_evacuations(Arc::clone(&r));
        (grpc, r)
    }

    #[tokio::test]
    async fn set_shard_maintenance_flips_flag_in_shared_store() {
        let (grpc, store) = fixture_with_maintenance();
        let shard = grpc.bootstrap_shard;
        assert!(!store.is_in_maintenance(shard));
        grpc.set_shard_maintenance(Request::new(pb::SetShardMaintenanceRequest {
            shard_id: shard.0.to_string(),
            enabled: true,
        }))
        .await
        .expect("ok");
        assert!(
            store.is_in_maintenance(shard),
            "admin RPC must flip the same atomic the data path consults"
        );
    }

    /// I-A7: recorded before and after, and not done if it cannot be.
    #[tokio::test]
    async fn shard_maintenance_is_recorded_or_refused() {
        use kiseki_audit::store::AuditOps;
        let set = |shard: ShardId| {
            let mut req = Request::new(pb::SetShardMaintenanceRequest {
                shard_id: shard.0.to_string(),
                enabled: true,
            });
            req.extensions_mut()
                .insert(AdminIdentity("CN=ops-alice".into()));
            req
        };
        let (grpc, store) = fixture_with_maintenance();
        let shard = grpc.bootstrap_shard;
        let owner = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(7));
        let log = Arc::new(kiseki_log::MemShardStore::new());
        log.create_shard(
            shard,
            owner,
            kiseki_common::ids::NodeId(0),
            kiseki_log::shard::ShardConfig::default(),
        );
        let grpc = grpc.with_log_store(log);
        let audit = Arc::new(kiseki_audit::store::AuditLog::new());
        let grpc = grpc.with_audit(Arc::clone(&audit) as Arc<dyn AuditOps + Send + Sync>);
        grpc.set_shard_maintenance(set(shard)).await.expect("ok");
        assert!(store.is_in_maintenance(shard));
        let trail: Vec<(String, String)> = audit
            .query(&kiseki_audit::store::AuditQuery {
                tenant_id: Some(owner),
                from: kiseki_common::ids::SequenceNumber(0),
                limit: 100,
                event_type: None,
            })
            .into_iter()
            .map(|e| (e.actor.into_string(), e.description.into_string()))
            .collect();
        let action = format!("SetShardMaintenance {} enabled=true", shard.0);
        assert_eq!(
            trail,
            vec![
                ("CN=ops-alice".to_owned(), format!("{action}: requested")),
                ("CN=ops-alice".to_owned(), format!("{action}: applied")),
            ]
        );

        let (grpc, store) = fixture_with_maintenance();
        let grpc = grpc.with_audit(
            Arc::new(kiseki_audit::testing::RefusingAudit) as Arc<dyn AuditOps + Send + Sync>
        );
        let err = grpc.set_shard_maintenance(set(shard)).await.unwrap_err();
        assert_eq!(err.code(), Code::Unavailable);
        assert!(!store.is_in_maintenance(shard));
    }

    #[tokio::test]
    async fn set_shard_maintenance_disable_clears_flag() {
        let (grpc, store) = fixture_with_maintenance();
        store.set(grpc.bootstrap_shard, true);
        grpc.set_shard_maintenance(Request::new(pb::SetShardMaintenanceRequest {
            shard_id: grpc.bootstrap_shard.0.to_string(),
            enabled: false,
        }))
        .await
        .expect("ok");
        assert!(!store.is_in_maintenance(grpc.bootstrap_shard));
    }

    #[tokio::test]
    async fn set_shard_maintenance_unknown_shard_returns_not_found() {
        let (grpc, _) = fixture_with_maintenance();
        let r = grpc
            .set_shard_maintenance(Request::new(pb::SetShardMaintenanceRequest {
                shard_id: uuid::Uuid::from_u128(7).to_string(),
                enabled: true,
            }))
            .await;
        let err = r.expect_err("must error");
        assert_eq!(err.code(), Code::NotFound);
    }

    #[tokio::test]
    async fn set_shard_maintenance_invalid_uuid_returns_invalid_argument() {
        let (grpc, _) = fixture_with_maintenance();
        let r = grpc
            .set_shard_maintenance(Request::new(pb::SetShardMaintenanceRequest {
                shard_id: "not-a-uuid".into(),
                enabled: true,
            }))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::InvalidArgument);
    }

    #[tokio::test]
    async fn set_shard_maintenance_empty_id_returns_invalid_argument() {
        let (grpc, _) = fixture_with_maintenance();
        let r = grpc
            .set_shard_maintenance(Request::new(pb::SetShardMaintenanceRequest {
                shard_id: String::new(),
                enabled: false,
            }))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::InvalidArgument);
    }

    #[tokio::test]
    async fn set_shard_maintenance_without_dep_returns_failed_precondition() {
        let r = fixture_empty()
            .set_shard_maintenance(Request::new(pb::SetShardMaintenanceRequest {
                shard_id: uuid::Uuid::nil().to_string(),
                enabled: true,
            }))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn cancel_evacuation_cancels_registered_progress() {
        use kiseki_chunk::evacuation::EvacuationProgress;
        let (grpc, registry) = fixture_with_evacuations();
        let progress = Arc::new(EvacuationProgress::new([0xAB; 16], 100));
        registry.register("evac-001".into(), Arc::clone(&progress));
        grpc.cancel_evacuation(Request::new(pb::CancelEvacuationRequest {
            evacuation_id: "evac-001".into(),
        }))
        .await
        .expect("ok");
        assert!(progress
            .cancelled
            .load(std::sync::atomic::Ordering::Acquire));
    }

    #[tokio::test]
    async fn cancel_evacuation_unknown_id_returns_not_found() {
        let (grpc, _) = fixture_with_evacuations();
        let r = grpc
            .cancel_evacuation(Request::new(pb::CancelEvacuationRequest {
                evacuation_id: "no-such-evac".into(),
            }))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::NotFound);
    }

    #[tokio::test]
    async fn cancel_evacuation_empty_id_returns_invalid_argument() {
        let (grpc, _) = fixture_with_evacuations();
        let r = grpc
            .cancel_evacuation(Request::new(pb::CancelEvacuationRequest {
                evacuation_id: String::new(),
            }))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::InvalidArgument);
    }

    #[tokio::test]
    async fn cancel_evacuation_without_dep_returns_failed_precondition() {
        let r = fixture_empty()
            .cancel_evacuation(Request::new(pb::CancelEvacuationRequest {
                evacuation_id: "x".into(),
            }))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn trigger_scrub_without_dep_returns_failed_precondition() {
        let r = fixture_empty()
            .trigger_scrub(Request::new(pb::TriggerScrubRequest::default()))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn repair_chunk_without_dep_returns_failed_precondition() {
        let r = fixture_empty()
            .repair_chunk(Request::new(pb::AdminRepairChunkRequest::default()))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::FailedPrecondition);
    }

    // --- ADR-057 §1: admin-triggered chunk repair is audited ---

    #[tokio::test]
    async fn admin_action_is_recorded_in_the_audit_log() {
        use kiseki_audit::store::{AuditLog, AuditOps, AuditQuery};

        let audit = Arc::new(AuditLog::new());
        let svc = StorageAdminGrpc::for_tests()
            .with_audit(Arc::clone(&audit) as Arc<dyn AuditOps + Send + Sync>);

        svc.audit_admin_action("chunk repair of deadbeef accepted".into());

        let events = audit.query(&AuditQuery {
            tenant_id: None,
            from: kiseki_common::ids::SequenceNumber(1),
            limit: 10,
            event_type: None,
        });
        assert_eq!(events.len(), 1, "the admin action should be recorded once");
        assert_eq!(
            events[0].event_type,
            kiseki_audit::event::AuditEventType::AdminAction
        );
        assert_eq!(events[0].actor, "storage-admin-rpc");
        assert!(
            events[0].description.contains("chunk repair of deadbeef"),
            "description should name the chunk: {}",
            events[0].description
        );
        // ADR-057 §4: the emitter leaves the timestamp zero and `append`
        // fills it. If central stamping regresses this catches it here
        // too — an emission is only useful if the event can be ordered.
        assert!(
            events[0].timestamp.wall.millis_since_epoch > 1_600_000_000_000,
            "append should have stamped the timestamp, got {}",
            events[0].timestamp.wall.millis_since_epoch
        );
    }

    #[tokio::test]
    async fn admin_action_without_an_audit_log_is_a_no_op() {
        // `for_tests()` attaches no audit log. Emission must be skipped
        // rather than panicking or fabricating a sink, so a runtime that
        // has not wired one still serves admin RPCs.
        StorageAdminGrpc::for_tests().audit_admin_action("no sink attached".into());
    }

    #[tokio::test]
    async fn repair_chunk_invalid_hex_returns_invalid_argument() {
        // We need a fixture with scrub wired to even get past the
        // dep check. The scrub scheduler is heavy to construct in
        // a unit test, so the cheapest path is to set up a fake by
        // testing parse_chunk_id_hex directly.
        let r = parse_chunk_id_hex("not-32-bytes");
        assert_eq!(r.expect_err("err").code(), Code::InvalidArgument);
    }

    #[test]
    fn parse_chunk_id_hex_round_trips_with_hex_encode() {
        let bytes: [u8; 32] = [0x42; 32];
        let s = hex_encode_chunk(bytes);
        let parsed = parse_chunk_id_hex(&s).expect("ok");
        assert_eq!(parsed.0, bytes);
    }

    #[test]
    fn parse_chunk_id_hex_rejects_non_hex_chars() {
        // Right length, but contains a non-hex char.
        let bad = "g".repeat(64);
        assert!(parse_chunk_id_hex(&bad).is_err());
    }

    #[test]
    fn parse_shard_id_round_trips_with_uuid() {
        let u = uuid::Uuid::from_u128(0xdead_beef);
        let s = parse_shard_id(&u.to_string()).expect("ok");
        assert_eq!(s.0, u);
    }

    // -- W5 (Pool / device / shard mutations) — landed --

    /// Build a fixture with `chunk_store` + `evacuations` +
    /// `pool_mutations` all wired (W5 needs all three for the
    /// full surface). Returns the chunk store handle for tests
    /// that want to inspect post-RPC state.
    fn fixture_for_w5() -> (
        StorageAdminGrpc,
        Arc<dyn kiseki_chunk::AsyncChunkOps>,
        Arc<EvacuationRegistry>,
    ) {
        let store = ChunkStore::new();
        store.add_pool(AffinityPool {
            name: "primary".into(),
            durability: DurabilityStrategy::Replication { copies: 3 },
            capacity_bytes: 10_000,
            used_bytes: 0,
            device_class: kiseki_chunk::pool::DeviceClass::NvmeSsd,
            devices: vec![PoolDevice {
                id: "dev-1".into(),
                online: true,
            }],
            requires_migration: false,
            ..Default::default()
        });
        let chunk_store: Arc<dyn kiseki_chunk::AsyncChunkOps> = Arc::new(SyncBridge::new(store));
        let evacuations = Arc::new(EvacuationRegistry::new());
        let grpc = StorageAdminGrpc::for_tests()
            .with_chunk_store(Arc::clone(&chunk_store))
            .with_evacuations(Arc::clone(&evacuations))
            .with_pool_mutations(crate::pool_overrides::PoolMutationDeps::new());
        (grpc, chunk_store, evacuations)
    }

    #[tokio::test]
    async fn add_device_appends_to_pool_visible_via_list_devices() {
        let (grpc, _store, _) = fixture_for_w5();
        grpc.add_device(Request::new(pb::AddDeviceRequest {
            pool_name: "primary".into(),
            device_id: "new-dev".into(),
            capacity_bytes: 0,
            device_class: String::new(),
        }))
        .await
        .expect("ok");
        let r = grpc
            .list_devices(Request::new(pb::ListDevicesRequest::default()))
            .await
            .expect("ok");
        let ids: Vec<String> = r
            .into_inner()
            .devices
            .into_iter()
            .map(|d| d.device_id)
            .collect();
        assert!(ids.iter().any(|i| i == "new-dev"));
    }

    #[tokio::test]
    async fn add_device_duplicate_returns_already_exists() {
        let (grpc, _, _) = fixture_for_w5();
        grpc.add_device(Request::new(pb::AddDeviceRequest {
            pool_name: "primary".into(),
            device_id: "dev-1".into(), // already present in fixture
            capacity_bytes: 0,
            device_class: String::new(),
        }))
        .await
        .expect_err("should already exist");
    }

    #[tokio::test]
    async fn add_device_unknown_pool_returns_not_found() {
        let (grpc, _, _) = fixture_for_w5();
        let r = grpc
            .add_device(Request::new(pb::AddDeviceRequest {
                pool_name: "no-such".into(),
                device_id: "x".into(),
                capacity_bytes: 0,
                device_class: String::new(),
            }))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::NotFound);
    }

    #[tokio::test]
    async fn remove_device_strips_from_pool() {
        let (grpc, _, _) = fixture_for_w5();
        grpc.remove_device(Request::new(pb::RemoveDeviceRequest {
            device_id: "dev-1".into(),
        }))
        .await
        .expect("ok");
        let r = grpc
            .list_devices(Request::new(pb::ListDevicesRequest::default()))
            .await
            .expect("ok");
        assert_eq!(
            r.into_inner().devices,
            [] as [kiseki_proto::v1::DeviceInfo; 0]
        );
    }

    #[tokio::test]
    async fn remove_device_unknown_returns_not_found() {
        let (grpc, _, _) = fixture_for_w5();
        let r = grpc
            .remove_device(Request::new(pb::RemoveDeviceRequest {
                device_id: "no-such".into(),
            }))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::NotFound);
    }

    #[tokio::test]
    async fn evacuate_device_registers_in_evacuations() {
        let (grpc, _, registry) = fixture_for_w5();
        let r = grpc
            .evacuate_device(Request::new(pb::EvacuateDeviceRequest {
                device_id: "dev-1".into(),
                throughput_mb_s: 0,
            }))
            .await
            .expect("ok")
            .into_inner();
        assert_ne!(r.evacuation_id, "");
        assert!(registry.cancel(&r.evacuation_id), "id must be registered");
    }

    #[tokio::test]
    async fn evacuate_device_unknown_returns_not_found() {
        let (grpc, _, _) = fixture_for_w5();
        let r = grpc
            .evacuate_device(Request::new(pb::EvacuateDeviceRequest {
                device_id: "no-such".into(),
                throughput_mb_s: 0,
            }))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::NotFound);
    }

    #[tokio::test]
    async fn create_pool_then_get_pool_round_trips() {
        let (grpc, _, _) = fixture_for_w5();
        grpc.create_pool(Request::new(pb::CreatePoolRequest {
            pool_name: "secondary".into(),
            device_class: "ssd".into(),
            durability_kind: "replication".into(),
            replication_copies: 3,
            ec_data_shards: 0,
            ec_parity_shards: 0,
            initial_capacity_bytes: 1_000_000,
            role: String::new(),
            inline_threshold_bytes: 0,
            replication_ceiling_bytes: 0,
            requires_migration: false,
        }))
        .await
        .expect("ok");
        let r = grpc
            .get_pool(Request::new(pb::GetPoolRequest {
                pool_name: "secondary".into(),
            }))
            .await
            .expect("ok")
            .into_inner();
        assert_eq!(r.replication_copies, 3);
        assert_eq!(r.capacity_bytes, 1_000_000);
    }

    #[tokio::test]
    async fn create_pool_duplicate_returns_already_exists() {
        let (grpc, _, _) = fixture_for_w5();
        let r = grpc
            .create_pool(Request::new(pb::CreatePoolRequest {
                pool_name: "primary".into(),
                device_class: "nvme".into(),
                durability_kind: "replication".into(),
                replication_copies: 2,
                ec_data_shards: 0,
                ec_parity_shards: 0,
                initial_capacity_bytes: 0,
                role: String::new(),
                inline_threshold_bytes: 0,
                replication_ceiling_bytes: 0,
                requires_migration: false,
            }))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::AlreadyExists);
    }

    #[tokio::test]
    async fn create_pool_invalid_durability_returns_invalid_argument() {
        let (grpc, _, _) = fixture_for_w5();
        let r = grpc
            .create_pool(Request::new(pb::CreatePoolRequest {
                pool_name: "x".into(),
                device_class: "nvme".into(),
                durability_kind: "fast-and-loose".into(),
                replication_copies: 1,
                ec_data_shards: 0,
                ec_parity_shards: 0,
                initial_capacity_bytes: 0,
                role: String::new(),
                inline_threshold_bytes: 0,
                replication_ceiling_bytes: 0,
                requires_migration: false,
            }))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::InvalidArgument);
    }

    /// What is stored under that name counts as the audit log's (ADR-009 §4).
    #[tokio::test]
    async fn create_pool_refuses_the_name_of_the_audit_segments() {
        let (grpc, _, _) = fixture_for_w5();
        let pool = |name: &str| pb::CreatePoolRequest {
            pool_name: name.into(),
            device_class: "nvme".into(),
            durability_kind: "replication".into(),
            replication_copies: 3,
            ..Default::default()
        };
        let refused = grpc.create_pool(Request::new(pool(kiseki_chunk::AUDIT_SEGMENTS)));
        assert_eq!(refused.await.unwrap_err().code(), Code::InvalidArgument);
        grpc.create_pool(Request::new(pool("mine"))).await.unwrap();
    }

    // ADR-024 2026-05-31 amendment §"three-tier durability by size band"
    // ---------------------------------------------------------------

    #[tokio::test]
    async fn create_pool_inline_durability_round_trips() {
        let (grpc, _, _) = fixture_for_w5();
        grpc.create_pool(Request::new(pb::CreatePoolRequest {
            pool_name: "inline-meta".into(),
            device_class: "nvme".into(),
            durability_kind: "inline".into(),
            replication_copies: 0,
            ec_data_shards: 0,
            ec_parity_shards: 0,
            initial_capacity_bytes: 1_000_000_000,
            role: "inline".into(),
            inline_threshold_bytes: 16 * 1024,
            replication_ceiling_bytes: 0,
            requires_migration: false,
        }))
        .await
        .expect("ok");
        let r = grpc
            .get_pool(Request::new(pb::GetPoolRequest {
                pool_name: "inline-meta".into(),
            }))
            .await
            .expect("ok")
            .into_inner();
        assert_eq!(r.durability_kind, "inline");
        assert_eq!(r.role, "inline");
        assert_eq!(r.inline_threshold_bytes, 16 * 1024);
    }

    #[tokio::test]
    async fn create_pool_replication_ceiling_round_trips() {
        let (grpc, _, _) = fixture_for_w5();
        grpc.create_pool(Request::new(pb::CreatePoolRequest {
            pool_name: "fast-r3".into(),
            device_class: "nvme".into(),
            durability_kind: "replication".into(),
            replication_copies: 3,
            ec_data_shards: 0,
            ec_parity_shards: 0,
            initial_capacity_bytes: 10_000_000_000,
            role: "chunk".into(),
            inline_threshold_bytes: 0,
            replication_ceiling_bytes: 4 * 1024 * 1024,
            requires_migration: false,
        }))
        .await
        .expect("ok");
        let r = grpc
            .get_pool(Request::new(pb::GetPoolRequest {
                pool_name: "fast-r3".into(),
            }))
            .await
            .expect("ok")
            .into_inner();
        assert_eq!(r.durability_kind, "replication");
        assert_eq!(r.role, "chunk");
        assert_eq!(r.replication_copies, 3);
        assert_eq!(r.replication_ceiling_bytes, 4 * 1024 * 1024);
    }

    #[tokio::test]
    async fn create_pool_unknown_role_returns_invalid_argument() {
        let (grpc, _, _) = fixture_for_w5();
        let r = grpc
            .create_pool(Request::new(pb::CreatePoolRequest {
                pool_name: "bad-role".into(),
                device_class: "nvme".into(),
                durability_kind: "replication".into(),
                replication_copies: 3,
                ec_data_shards: 0,
                ec_parity_shards: 0,
                initial_capacity_bytes: 0,
                role: "frobnicator".into(),
                inline_threshold_bytes: 0,
                replication_ceiling_bytes: 0,
                requires_migration: false,
            }))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::InvalidArgument);
    }

    #[tokio::test]
    async fn create_pool_default_role_is_chunk_with_default_thresholds() {
        let (grpc, _, _) = fixture_for_w5();
        grpc.create_pool(Request::new(pb::CreatePoolRequest {
            pool_name: "defaults".into(),
            device_class: "nvme".into(),
            durability_kind: "replication".into(),
            replication_copies: 3,
            ec_data_shards: 0,
            ec_parity_shards: 0,
            initial_capacity_bytes: 0,
            role: String::new(),
            inline_threshold_bytes: 0,
            replication_ceiling_bytes: 0,
            requires_migration: false,
        }))
        .await
        .expect("ok");
        let r = grpc
            .get_pool(Request::new(pb::GetPoolRequest {
                pool_name: "defaults".into(),
            }))
            .await
            .expect("ok")
            .into_inner();
        assert_eq!(r.role, "chunk");
        // Server applied cluster defaults (16 KiB inline / 4 MiB rep ceiling).
        assert_eq!(
            r.inline_threshold_bytes,
            kiseki_chunk::pool::DEFAULT_INLINE_THRESHOLD_BYTES
        );
        assert_eq!(
            r.replication_ceiling_bytes,
            kiseki_chunk::pool::DEFAULT_REPLICATION_CEILING_BYTES
        );
    }

    #[tokio::test]
    async fn set_pool_durability_swaps_strategy_on_empty_pool() {
        let (grpc, _, _) = fixture_for_w5();
        grpc.set_pool_durability(Request::new(pb::SetPoolDurabilityRequest {
            pool_name: "primary".into(),
            durability_kind: "erasure_coding".into(),
            replication_copies: 0,
            ec_data_shards: 4,
            ec_parity_shards: 2,
        }))
        .await
        .expect("ok");
        let r = grpc
            .get_pool(Request::new(pb::GetPoolRequest {
                pool_name: "primary".into(),
            }))
            .await
            .expect("ok")
            .into_inner();
        assert_eq!(r.durability_kind, "erasure_coding");
        assert_eq!(r.ec_data_shards, 4);
        assert_eq!(r.ec_parity_shards, 2);
    }

    #[tokio::test]
    async fn set_pool_thresholds_writes_through_to_get_pool() {
        let (grpc, _, _) = fixture_for_w5();
        grpc.set_pool_thresholds(Request::new(pb::SetPoolThresholdsRequest {
            pool_name: "primary".into(),
            warning_threshold_pct: 60,
            critical_threshold_pct: 80,
            readonly_threshold_pct: 90,
            target_fill_pct: 75,
        }))
        .await
        .expect("ok");
        let r = grpc
            .get_pool(Request::new(pb::GetPoolRequest {
                pool_name: "primary".into(),
            }))
            .await
            .expect("ok")
            .into_inner();
        assert_eq!(r.warning_threshold_pct, 60);
        assert_eq!(r.critical_threshold_pct, 80);
        assert_eq!(r.readonly_threshold_pct, 90);
        assert_eq!(r.target_fill_pct, 75);
    }

    #[tokio::test]
    async fn set_pool_thresholds_validates_ordering() {
        let (grpc, _, _) = fixture_for_w5();
        let r = grpc
            .set_pool_thresholds(Request::new(pb::SetPoolThresholdsRequest {
                pool_name: "primary".into(),
                warning_threshold_pct: 90,
                critical_threshold_pct: 80, // less than warning — invalid
                readonly_threshold_pct: 95,
                target_fill_pct: 70,
            }))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::InvalidArgument);
    }

    #[tokio::test]
    async fn rebalance_pool_returns_unique_id_per_call() {
        let (grpc, _, _) = fixture_for_w5();
        let a = grpc
            .rebalance_pool(Request::new(pb::RebalancePoolRequest {
                pool_name: "primary".into(),
                throughput_mb_s: 0,
            }))
            .await
            .expect("ok")
            .into_inner();
        let b = grpc
            .rebalance_pool(Request::new(pb::RebalancePoolRequest {
                pool_name: "primary".into(),
                throughput_mb_s: 50,
            }))
            .await
            .expect("ok")
            .into_inner();
        assert_ne!(a.rebalance_id, b.rebalance_id);
    }

    #[tokio::test]
    async fn rebalance_pool_unknown_returns_not_found() {
        let (grpc, _, _) = fixture_for_w5();
        let r = grpc
            .rebalance_pool(Request::new(pb::RebalancePoolRequest {
                pool_name: "no-such".into(),
                throughput_mb_s: 0,
            }))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::NotFound);
    }

    /// Spin a `MemShardStore` and wire it into the admin handler;
    /// `SplitShard` needs a real `LogOps` so the trait method
    /// dispatches to `LogStore::split_shard`.
    fn fixture_with_log() -> (StorageAdminGrpc, ShardId) {
        use kiseki_log::{shard::ShardConfig, MemShardStore};
        let log: Arc<dyn LogOps + Send + Sync> = Arc::new(MemShardStore::new());
        let shard = ShardId(uuid::Uuid::from_u128(42));
        log.create_shard(
            shard,
            kiseki_common::ids::OrgId(uuid::Uuid::nil()),
            kiseki_common::ids::NodeId(0),
            ShardConfig::default(),
        );
        let grpc = StorageAdminGrpc::for_tests().with_log_store(log);
        (grpc, shard)
    }

    /// A split replays half of the log, and would bring old names back.
    #[tokio::test]
    async fn a_shard_with_data_is_not_split() {
        use kiseki_log::delta::OperationType;
        for (last, code) in [
            (OperationType::NamespaceCreate, None),
            (OperationType::Create, Some(tonic::Code::FailedPrecondition)),
            (OperationType::Rename, Some(tonic::Code::FailedPrecondition)),
        ] {
            let (grpc, shard) = fixture_with_log();
            let log = grpc.log_store.clone().unwrap();
            // More than one read of the log.
            for n in 0..=1024 {
                let append = kiseki_log::traits::AppendDeltaRequest {
                    shard_id: shard,
                    tenant_id: kiseki_common::ids::OrgId(uuid::Uuid::nil()),
                    operation: if n == 1024 {
                        last
                    } else {
                        OperationType::NamespaceCreate
                    },
                    timestamp: kiseki_common::time::DeltaTimestamp {
                        hlc: kiseki_common::time::HybridLogicalClock {
                            physical_ms: 0,
                            logical: 0,
                            node_id: kiseki_common::ids::NodeId(1),
                        },
                        wall: kiseki_common::time::WallTime {
                            millis_since_epoch: 0,
                            timezone: "UTC".into(),
                        },
                        quality: kiseki_common::time::ClockQuality::Ntp,
                    },
                    hashed_key: [1; 32],
                    chunk_refs: vec![],
                    payload: vec![1],
                    has_inline_data: false,
                };
                log.append_delta(append).await.unwrap();
            }
            let request = pb::SplitShardRequest {
                shard_id: shard.0.to_string(),
                pivot_key: String::new(),
            };
            let answer = grpc.split_shard(Request::new(request)).await;
            assert_eq!(answer.err().map(|e| e.code()), code, "{last:?}");
        }
    }

    #[tokio::test]
    async fn split_shard_returns_new_shard_id() {
        let (grpc, shard) = fixture_with_log();
        let r = grpc
            .split_shard(Request::new(pb::SplitShardRequest {
                shard_id: shard.0.to_string(),
                pivot_key: String::new(),
            }))
            .await
            .expect("ok")
            .into_inner();
        assert_eq!(r.left_shard_id, shard.0.to_string());
        assert_ne!(r.right_shard_id, "");
        assert_ne!(r.left_shard_id, r.right_shard_id);
    }

    /// `GetShard` must report the shard's real key range, and the range
    /// a split produces must be the true full-width midpoint.
    ///
    /// A shard is created spanning `[0x00…00, 0xff…ff)`, so the midpoint
    /// of `(start + end) / 2` is `0x7f` followed by 31 `0xff` bytes. The
    /// per-byte form this replaced (`start[i]/2 + end[i]/2`) would halve
    /// each byte independently and yield `0x7f` repeated 32 times — so
    /// byte 1 alone separates the correct computation from the defect.
    /// Confirmed by sabotage: restoring the per-byte form reds this test
    /// with `got byte1=0x7f`.
    ///
    /// **Which midpoint this covers.** The fixture wires no
    /// `cluster_control`, so `SplitShard` takes the single-node branch and
    /// the ranges are mutated by `LogOps::split_shard`, i.e. the midpoint
    /// in `kiseki-log`'s `store.rs`. This handler's *own*
    /// `compute_midpoint` call feeds `ControlCommand::RecordSplit` and is
    /// reached only when a control-plane handle is present — no unit
    /// fixture exercises it, and the `@integration` scenario
    /// "a split's new shard is enumerable and its range is the true
    /// midpoint" in `multi-node-raft.feature` is what covers that path.
    #[tokio::test]
    async fn scenario_get_shard_reports_the_true_split_midpoint_as_the_range_boundary() {
        let (grpc, shard) = fixture_with_log();
        let split = grpc
            .split_shard(Request::new(pb::SplitShardRequest {
                shard_id: shard.0.to_string(),
                pivot_key: String::new(),
            }))
            .await
            .expect("split ok")
            .into_inner();

        let left = grpc
            .get_shard(Request::new(pb::GetShardRequest {
                shard_id: split.left_shard_id.clone(),
            }))
            .await
            .expect("left readable")
            .into_inner();
        let right = grpc
            .get_shard(Request::new(pb::GetShardRequest {
                shard_id: split.right_shard_id.clone(),
            }))
            .await
            .expect("right readable")
            .into_inner();

        // The ranges must be reported at all — the old handler had no
        // such field and no way to read one.
        assert_eq!(left.range_end.len(), 32, "left range_end must be 32 bytes");
        assert_eq!(
            right.range_start.len(),
            32,
            "right range_start must be 32 bytes"
        );

        // The boundary is the true 256-bit midpoint: 0x7f then all 0xff.
        let mut expected = [0xffu8; 32];
        expected[0] = 0x7f;
        assert_eq!(
            right.range_start, expected,
            "split boundary must be the full-width midpoint 0x7fff…ff, not \
             the per-byte 0x7f7f…7f; got byte1={:#04x}",
            right.range_start[1],
        );
        // The discriminator, stated on its own so a failure is unambiguous.
        assert_eq!(
            right.range_start[1], 0xff,
            "byte 1 of the boundary is 0x7f under the per-byte midpoint and \
             0xff under the correct one"
        );

        // The two halves must tile the original range exactly.
        assert_eq!(left.range_end, right.range_start, "halves must be adjacent");
        assert_eq!(
            left.range_start,
            vec![0x00u8; 32],
            "left keeps the old start"
        );
        assert_eq!(right.range_end, vec![0xffu8; 32], "right keeps the old end");

        // And the source must still be able to serve keys.
        assert!(
            left.range_start < left.range_end,
            "source shard must not be left with an empty range"
        );
    }

    /// The shard a split creates must be readable through `GetShard`.
    ///
    /// The previous handler compared the requested id against
    /// `bootstrap_admin_shard_info()` and returned `NOT_FOUND` for anything
    /// else, so `SplitShard` — on this same service — produced a shard no
    /// admin client could inspect. It also reported `entry_count` and
    /// `last_applied_log_index` as hardcoded zero for the one shard it
    /// did answer for; both now come from the store.
    #[tokio::test]
    async fn scenario_get_shard_resolves_a_shard_the_bootstrap_stub_could_not() {
        let (grpc, shard) = fixture_with_log();
        let split = grpc
            .split_shard(Request::new(pb::SplitShardRequest {
                shard_id: shard.0.to_string(),
                pivot_key: String::new(),
            }))
            .await
            .expect("split ok")
            .into_inner();

        // The new shard's id is not the bootstrap shard's.
        let bootstrap = grpc.bootstrap_admin_shard_info().shard_id;
        assert_ne!(
            split.right_shard_id, bootstrap,
            "the new shard must differ from the bootstrap shard, or this \
             test cannot distinguish the fix"
        );

        let got = grpc
            .get_shard(Request::new(pb::GetShardRequest {
                shard_id: split.right_shard_id.clone(),
            }))
            .await
            .expect("the new shard must be readable")
            .into_inner();
        assert_eq!(got.shard_id, split.right_shard_id);
    }

    /// A genuinely absent shard must still be `NOT_FOUND` once the store is
    /// consulted — the new path must not turn every unknown id into an
    /// internal error or an empty success.
    #[tokio::test]
    async fn scenario_get_shard_still_refuses_an_unknown_id_through_the_store() {
        let (grpc, _) = fixture_with_log();
        let err = grpc
            .get_shard(Request::new(pb::GetShardRequest {
                shard_id: uuid::Uuid::from_u128(0x00C0_FFEE).to_string(),
            }))
            .await
            .expect_err("unknown shard must be refused");
        assert_eq!(err.code(), Code::NotFound);
    }

    #[tokio::test]
    async fn split_shard_unknown_returns_not_found() {
        let (grpc, _) = fixture_with_log();
        let r = grpc
            .split_shard(Request::new(pb::SplitShardRequest {
                shard_id: uuid::Uuid::from_u128(999).to_string(),
                pivot_key: String::new(),
            }))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::NotFound);
    }

    /// Delegating `LogOps` wrapper whose `gc_boundary` reports a
    /// pruned delta log. Pins the P3a fail-fast refusal gate
    /// (GH #223, error-taxonomy 41b23b5): `SplitShard` on a pruned
    /// shard must refuse with `FAILED_PRECONDITION` — the typed
    /// `DeltaLogPruned` class, not an opaque INTERNAL — and must do
    /// so BEFORE any topology mutation.
    struct PrunedBoundaryLog {
        inner: Arc<dyn LogOps + Send + Sync>,
        boundary: u64,
    }

    #[async_trait::async_trait]
    impl LogOps for PrunedBoundaryLog {
        async fn append_once(
            &self,
            req: kiseki_log::traits::AppendChunkAndDeltaRequest,
            _seq: kiseki_log::intent::PerspectiveSeq,
        ) -> Result<kiseki_log::traits::Placed, kiseki_log::error::LogError> {
            let at = self.append_chunk_and_delta_with_forwarding(req).await?;
            Ok(kiseki_log::traits::Placed::In(at))
        }

        async fn append_delta(
            &self,
            req: kiseki_log::traits::AppendDeltaRequest,
        ) -> Result<kiseki_common::ids::SequenceNumber, kiseki_log::error::LogError> {
            self.inner.append_delta(req).await
        }
        async fn put_intent_and_fan(
            &self,
            shard_id: ShardId,
            intent: kiseki_log::intent::WriteIntent,
        ) -> Result<(), kiseki_log::error::LogError> {
            self.inner.put_intent_and_fan(shard_id, intent).await
        }
        async fn read_deltas(
            &self,
            req: kiseki_log::traits::ReadDeltasRequest,
        ) -> Result<Vec<kiseki_log::delta::Delta>, kiseki_log::error::LogError> {
            self.inner.read_deltas(req).await
        }
        async fn shard_health(
            &self,
            shard_id: ShardId,
        ) -> Result<kiseki_log::shard::ShardInfo, kiseki_log::error::LogError> {
            self.inner.shard_health(shard_id).await
        }
        async fn gc_boundary(
            &self,
            _shard_id: ShardId,
        ) -> Result<kiseki_common::ids::SequenceNumber, kiseki_log::error::LogError> {
            Ok(kiseki_common::ids::SequenceNumber(self.boundary))
        }
        async fn set_maintenance(
            &self,
            shard_id: ShardId,
            enabled: bool,
        ) -> Result<(), kiseki_log::error::LogError> {
            self.inner.set_maintenance(shard_id, enabled).await
        }
        async fn truncate_log(
            &self,
            shard_id: ShardId,
        ) -> Result<kiseki_common::ids::SequenceNumber, kiseki_log::error::LogError> {
            self.inner.truncate_log(shard_id).await
        }
        async fn compact_shard(
            &self,
            shard_id: ShardId,
        ) -> Result<u64, kiseki_log::error::LogError> {
            self.inner.compact_shard(shard_id).await
        }
        fn create_shard(
            &self,
            shard_id: ShardId,
            tenant_id: kiseki_common::ids::OrgId,
            node_id: kiseki_common::ids::NodeId,
            config: kiseki_log::shard::ShardConfig,
        ) {
            self.inner
                .create_shard(shard_id, tenant_id, node_id, config);
        }
        fn update_shard_range(
            &self,
            shard_id: ShardId,
            range_start: [u8; 32],
            range_end: [u8; 32],
        ) {
            self.inner
                .update_shard_range(shard_id, range_start, range_end);
        }
        fn set_shard_state(&self, shard_id: ShardId, state: kiseki_log::shard::ShardState) {
            self.inner.set_shard_state(shard_id, state);
        }
        fn set_shard_config(&self, shard_id: ShardId, config: kiseki_log::shard::ShardConfig) {
            self.inner.set_shard_config(shard_id, config);
        }
        fn split_shard(
            &self,
            shard_id: ShardId,
            new_shard_id: ShardId,
            node_id: kiseki_common::ids::NodeId,
        ) -> Result<ShardId, kiseki_log::error::LogError> {
            self.inner.split_shard(shard_id, new_shard_id, node_id)
        }
        async fn register_consumer(
            &self,
            shard_id: ShardId,
            consumer: &str,
            position: kiseki_common::ids::SequenceNumber,
        ) -> Result<(), kiseki_log::error::LogError> {
            self.inner
                .register_consumer(shard_id, consumer, position)
                .await
        }
        async fn advance_watermark(
            &self,
            shard_id: ShardId,
            consumer: &str,
            position: kiseki_common::ids::SequenceNumber,
        ) -> Result<(), kiseki_log::error::LogError> {
            self.inner
                .advance_watermark(shard_id, consumer, position)
                .await
        }
    }

    #[tokio::test]
    async fn split_shard_pruned_boundary_refuses_failed_precondition() {
        use kiseki_log::{shard::ShardConfig, MemShardStore};
        let inner: Arc<dyn LogOps + Send + Sync> = Arc::new(MemShardStore::new());
        let shard = ShardId(uuid::Uuid::from_u128(42));
        inner.create_shard(
            shard,
            kiseki_common::ids::OrgId(uuid::Uuid::nil()),
            kiseki_common::ids::NodeId(0),
            ShardConfig::default(),
        );
        // Boundary 8 echoes the 2026-06-10 Tier-2 run's observed
        // bootstrap-shard boundary; any value > 1 trips the gate.
        let log: Arc<dyn LogOps + Send + Sync> = Arc::new(PrunedBoundaryLog { inner, boundary: 8 });
        let grpc = StorageAdminGrpc::for_tests().with_log_store(log);
        let err = grpc
            .split_shard(Request::new(pb::SplitShardRequest {
                shard_id: shard.0.to_string(),
                pivot_key: String::new(),
            }))
            .await
            .expect_err("pruned shard must refuse the split");
        assert_eq!(
            err.code(),
            Code::FailedPrecondition,
            "DeltaLogPruned must surface as FAILED_PRECONDITION \
             (kiseki_log::grpc::to_status parity), got {:?}: {}",
            err.code(),
            err.message(),
        );
        assert!(
            err.message().contains("pruned"),
            "refusal must cite the pruned delta log, got: {}",
            err.message(),
        );
    }

    #[tokio::test]
    async fn merge_shards_validates_distinct_shards() {
        let (grpc, shard) = fixture_with_log();
        let r = grpc
            .merge_shards(Request::new(pb::MergeShardsRequest {
                left_shard_id: shard.0.to_string(),
                right_shard_id: shard.0.to_string(),
            }))
            .await;
        assert_eq!(r.expect_err("err").code(), Code::InvalidArgument);
    }

    /// ADR-010 §3: a node that is on its own says so, and one that cannot confirm how far
    /// the control plane is says nothing.
    #[tokio::test]
    async fn only_a_node_that_knows_says_what_is_retained() {
        let tenant = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(7));
        let of = |cluster_nodes: Vec<u64>, cluster_control| StorageAdminGrpc {
            cluster_nodes,
            cluster_control,
            ..StorageAdminGrpc::for_tests()
        };
        let alone = of(vec![1], None).retained_of(tenant).await.unwrap();
        assert!(alone.alone && alone.namespaces.is_empty());
        let unwired = of(vec![1, 2, 3], None).retained_of(tenant).await;
        assert_eq!(unwired.unwrap_err().code(), Code::FailedPrecondition);

        let listener = kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
        // The two others are away, so there is no leader.
        let peers = (1..=3).map(|n| (n, format!("127.0.0.1:{n}"))).collect();
        let cut_off = crate::cluster_control::OpenRaftControlStore::new(
            1,
            &peers,
            None,
            &listener.registry(),
            Arc::new(crate::cluster_control::NoopApplyHook),
            true,
            None,
            None,
            None,
        )
        .await
        .expect("control store");
        let cut_off = of(vec![1, 2, 3], Some(Arc::new(cut_off)));
        let said = cut_off.retained_of(tenant).await;
        assert_eq!(said.unwrap_err().code(), Code::Unavailable);
    }

    /// The split rule through the handler, against a live single-node
    /// control plane: apply refuses a wrong midpoint, and a map change that
    /// was not prepared (I-L17), as `FAILED_PRECONDITION`.
    #[tokio::test]
    async fn submit_control_command_refuses_a_split_outside_the_source_range() {
        use crate::cluster_control::{ControlCommand as C, OpenRaftControlStore};
        use kiseki_common::ids::{NodeId, OrgId};
        let listener = kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
        let registry = listener.registry();
        let mut peers = std::collections::BTreeMap::new();
        peers.insert(1, "127.0.0.1:1".to_owned());
        let ctrl = Arc::new(
            OpenRaftControlStore::new(
                1,
                &peers,
                None,
                &registry,
                Arc::new(crate::cluster_control::NoopApplyHook),
                true,
                None,
                None,
                None,
            )
            .await
            .expect("control store")
            .elected()
            .await,
        );
        // Not 1: that is the bootstrap shard, which no map holds.
        let source = ShardId(uuid::Uuid::from_u128(5));
        let mut lo = [0u8; 32];
        lo[0] = 0x10;
        let mut hi = [0u8; 32];
        hi[0] = 0x80;
        ctrl.submit(C::CreateNamespace {
            namespace_id: "ns".into(),
            tenant_id: OrgId(uuid::Uuid::nil()),
            shards: vec![crate::cluster_control::commands::ShardRecord {
                shard_id: source,
                range_start: lo,
                range_end: hi,
                leader_node: NodeId(1),
                members: vec![],
            }],
            fidelity: crate::cluster_control::commands::NamespaceFidelity::default(),
        })
        .await
        .expect("namespace");
        let grpc = StorageAdminGrpc {
            self_node_id: 1,
            cluster_control: Some(Arc::clone(&ctrl)),
            ..StorageAdminGrpc::for_tests()
        };
        let prepared = |midpoint: [u8; 32]| crate::cluster_control::splits::PreparedSplit {
            number: 0,
            namespace_id: "ns".into(),
            source,
            new: ShardId(uuid::Uuid::from_u128(2)),
            midpoint,
            leader: NodeId(1),
            members: vec![NodeId(1)],
        };
        let mid = kiseki_log::auto_split::compute_midpoint(&lo, &hi).unwrap();
        let shards = || async { ctrl.state().namespace("ns").await.unwrap().shards.len() };
        for (cmd, want) in [
            (
                prepared([0xff; 32]).prepare(),
                tonic::Code::FailedPrecondition,
            ),
            // A reservation could still come before this one is applied.
            (prepared(mid).record(), tonic::Code::Unavailable),
            (
                crate::cluster_control::ControlCommand::AbandonSplit {
                    source_shard_id: source,
                    new_shard_id: ShardId(uuid::Uuid::from_u128(2)),
                },
                tonic::Code::Unavailable,
            ),
            (prepared(mid).prepare(), tonic::Code::Ok),
        ] {
            let request = pb::SubmitControlCommandRequest {
                command_json: serde_json::to_vec(&cmd).unwrap(),
                wait_for_voters: false,
            };
            let answer = grpc.submit_control_command(Request::new(request)).await;
            let code = answer.err().map_or(tonic::Code::Ok, |e| e.code());
            assert_eq!(code, want, "{cmd}");
            assert_eq!(shards().await, 1, "{cmd}");
        }
        ctrl.submit(prepared(mid).record()).await.expect("recorded");
        assert_eq!(shards().await, 2);
    }

    /// D41: a node cannot end a split, or put it in the map, against the log
    /// of the shard that is split.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_forwarded_outcome_of_a_split_must_be_in_the_shards_log() {
        use crate::cluster_control::{ControlCommand as C, OpenRaftControlStore};
        use kiseki_common::ids::{NodeId, OrgId};
        let listener = kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
        let registry = listener.registry();
        let peers = std::collections::BTreeMap::from([(1, "127.0.0.1:1".to_owned())]);
        let ctrl = OpenRaftControlStore::new(
            1,
            &peers,
            None,
            &registry,
            Arc::new(crate::cluster_control::NoopApplyHook),
            true,
            None,
            None,
            None,
        );
        let ctrl = Arc::new(ctrl.await.expect("control store").elected().await);
        let source = ShardId(uuid::Uuid::from_u128(5));
        let split = crate::cluster_control::splits::PreparedSplit {
            number: 0,
            namespace_id: "ns".into(),
            source,
            new: ShardId(uuid::Uuid::from_u128(6)),
            midpoint: kiseki_log::auto_split::compute_midpoint(&[0; 32], &[0xff; 32]).unwrap(),
            leader: NodeId(1),
            members: vec![NodeId(1)],
        };
        let create = C::CreateNamespace {
            namespace_id: "ns".into(),
            tenant_id: OrgId(uuid::Uuid::nil()),
            shards: vec![crate::cluster_control::commands::ShardRecord {
                shard_id: source,
                range_start: [0; 32],
                range_end: [0xff; 32],
                leader_node: NodeId(1),
                members: vec![NodeId(1)],
            }],
            fidelity: crate::cluster_control::commands::NamespaceFidelity::default(),
        };
        ctrl.submit(create).await.expect("namespace");
        ctrl.submit(split.prepare()).await.expect("prepared");
        let number = ctrl.state().prepared_split(source).await.unwrap().number;

        let peers = std::collections::BTreeMap::new();
        let store = Arc::new(kiseki_log::RaftShardStore::new(1, peers, None));
        let config = kiseki_log::ShardConfig::default();
        store.create_shard(source, OrgId(uuid::Uuid::nil()), NodeId(1), config, None);
        let grpc = StorageAdminGrpc {
            self_node_id: 1,
            cluster_control: Some(Arc::clone(&ctrl)),
            raft_store: Some(Arc::clone(&store)),
            ..StorageAdminGrpc::for_tests()
        };
        let forward = async |cmd: &C| {
            let request = pb::SubmitControlCommandRequest {
                command_json: serde_json::to_vec(cmd).unwrap(),
                wait_for_voters: false,
            };
            let answer = grpc.submit_control_command(Request::new(request)).await;
            answer.err().map(|e| e.code())
        };
        let abandon = C::AbandonSplit {
            source_shard_id: source,
            new_shard_id: split.new,
        };
        let unavailable = Some(tonic::Code::Unavailable);
        assert_eq!(forward(&abandon).await, unavailable, "not decided");
        assert_eq!(forward(&split.record()).await, unavailable, "not cut");
        assert!(ctrl.state().prepared_split(source).await.is_some());

        store.initialize_shard_async(source).await.expect("members");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while let Err(e) = store.abort_split(source, number).await {
            assert!(std::time::Instant::now() < deadline, "{e}");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(forward(&split.record()).await, unavailable, "ruled out");
        assert_eq!(forward(&abandon).await, None);
        assert!(ctrl.state().prepared_split(source).await.is_none());
        assert_eq!(forward(&abandon).await, None, "a repetition");
        let refused = Some(tonic::Code::FailedPrecondition);
        assert_eq!(forward(&split.record()).await, refused, "given up");
        // Its first answer was lost, and the second try finds the id used.
        let answer = grpc.split_in_cluster(&ctrl, source, split.new).await;
        assert_eq!(answer.unwrap_err().code(), tonic::Code::Aborted);
        // Its runtime must not end in async code.
        std::mem::forget(store);
    }

    /// In a cluster nothing would route to the upper half of a shard that no
    /// map has, and the log's own old split is not a way around that.
    #[tokio::test]
    async fn split_shard_refuses_the_bootstrap_shard_of_a_cluster() {
        use crate::cluster_control::state_machine::BOOTSTRAP_SHARD;
        use crate::cluster_control::OpenRaftControlStore;
        use kiseki_common::ids::{NodeId, OrgId};
        use kiseki_log::{shard::ShardConfig, MemShardStore};
        let log: Arc<dyn LogOps + Send + Sync> = Arc::new(MemShardStore::new());
        log.create_shard(
            BOOTSTRAP_SHARD,
            OrgId(uuid::Uuid::nil()),
            NodeId(0),
            ShardConfig::default(),
        );
        let before = log.shard_health(BOOTSTRAP_SHARD).await.unwrap();
        let listener = kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
        let registry = listener.registry();
        let mut peers = std::collections::BTreeMap::new();
        peers.insert(1, "127.0.0.1:1".to_owned());
        let ctrl = Arc::new(
            OpenRaftControlStore::new(
                1,
                &peers,
                None,
                &registry,
                Arc::new(crate::cluster_control::NoopApplyHook),
                true,
                None,
                None,
                None,
            )
            .await
            .expect("control store")
            .elected()
            .await,
        );
        let grpc = StorageAdminGrpc {
            self_node_id: 1,
            cluster_control: Some(Arc::clone(&ctrl)),
            ..StorageAdminGrpc::for_tests().with_log_store(Arc::clone(&log))
        };
        let err = grpc
            .split_shard(Request::new(pb::SplitShardRequest {
                shard_id: BOOTSTRAP_SHARD.0.to_string(),
                pivot_key: String::new(),
            }))
            .await
            .expect_err("in no map");
        assert_eq!(err.code(), tonic::Code::FailedPrecondition, "{err:?}");
        assert_eq!(ctrl.state().prepared_splits().await, []);
        assert_eq!(
            log.shard_health(BOOTSTRAP_SHARD).await.unwrap().range_end,
            before.range_end,
            "the log store is not split"
        );
    }

    /// I-A7 (shard topology changes): a split is recorded before the
    /// topology entry that carries it, then its outcome with both halves,
    /// attributed to the admin.
    #[tokio::test]
    async fn a_split_is_recorded_before_and_after() {
        use kiseki_audit::store::AuditOps;
        let (grpc, _) = fixture_with_log();
        // In the trail of the tenant whose shard it is.
        let owner = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(7));
        let shard = ShardId(uuid::Uuid::from_u128(43));
        grpc.log_store.as_ref().expect("log").create_shard(
            shard,
            owner,
            kiseki_common::ids::NodeId(0),
            kiseki_log::shard::ShardConfig::default(),
        );
        let audit = Arc::new(kiseki_audit::store::AuditLog::new());
        let grpc = grpc.with_audit(Arc::clone(&audit) as Arc<dyn AuditOps + Send + Sync>);
        let mut req = Request::new(pb::SplitShardRequest {
            shard_id: shard.0.to_string(),
            pivot_key: String::new(),
        });
        req.extensions_mut()
            .insert(AdminIdentity("CN=ops-alice".into()));
        let r = grpc.split_shard(req).await.expect("split").into_inner();
        let trail: Vec<(String, String)> = audit
            .query(&kiseki_audit::store::AuditQuery {
                tenant_id: Some(owner),
                from: kiseki_common::ids::SequenceNumber(0),
                limit: 100,
                event_type: None,
            })
            .into_iter()
            .map(|e| (e.actor.into_string(), e.description.into_string()))
            .collect();
        let action = format!("SplitShard {} into {}", shard.0, r.right_shard_id);
        assert_eq!(
            trail,
            vec![
                ("CN=ops-alice".to_owned(), format!("{action}: requested")),
                ("CN=ops-alice".to_owned(), format!("{action}: applied")),
            ]
        );
    }

    /// I-A7, route (a): a split the audit log cannot record is not made.
    #[tokio::test]
    async fn a_split_the_audit_log_cannot_record_is_not_made() {
        use kiseki_audit::store::AuditOps;
        let (grpc, shard) = fixture_with_log();
        let log = grpc.log_store.clone().expect("log");
        let before = log.shard_health(shard).await.expect("shard").range_end;
        let grpc = grpc.with_audit(
            Arc::new(kiseki_audit::testing::RefusingAudit) as Arc<dyn AuditOps + Send + Sync>
        );
        let err = grpc
            .split_shard(Request::new(pb::SplitShardRequest {
                shard_id: shard.0.to_string(),
                pivot_key: String::new(),
            }))
            .await
            .expect_err("refused");
        assert_eq!(err.code(), tonic::Code::Unavailable);
        assert_eq!(
            log.shard_health(shard).await.expect("shard").range_end,
            before,
            "the unrecorded split took effect"
        );
    }

    #[test]
    fn only_transport_failures_of_a_forward_are_retried() {
        use tonic::Code as K;
        // An h2 reset mid-call surfaces as Cancelled; a retry is safe
        // because the same command is resent and apply records an exact
        // retry once.
        for code in [
            K::Unavailable,
            K::Unknown,
            K::DeadlineExceeded,
            K::Cancelled,
            K::Aborted,
            K::ResourceExhausted,
        ] {
            assert!(forward_error_is_transient(code), "{code:?}");
        }
        for code in [
            K::FailedPrecondition,
            K::PermissionDenied,
            K::InvalidArgument,
            K::NotFound,
            K::Internal,
            K::Unauthenticated,
        ] {
            assert!(!forward_error_is_transient(code), "{code:?}");
        }
    }

    /// D41: the admission rule for a forwarded control command.
    #[test]
    fn a_forwarded_control_command_is_bound_to_one_other_voter() {
        use crate::cluster_control::ControlCommand as C;
        use kiseki_common::ids::NodeId;
        let voters = vec![
            (1, "node-1.cluster:9100".to_owned()),
            (2, "node-2.cluster:9100".to_owned()),
            (3, "node-3.cluster:9100".to_owned()),
        ];
        let hold = C::ReleaseRetentionHold {
            hold_id: "h".into(),
        };
        let split = |leader| C::PrepareSplit {
            namespace_id: "ns".into(),
            source_shard_id: ShardId(uuid::Uuid::from_u128(1)),
            new_shard_id: ShardId(uuid::Uuid::from_u128(2)),
            midpoint: [0x7f; 32],
            new_leader: NodeId(leader),
            new_members: Vec::new(),
        };
        let code = |r: Result<Option<u64>, Status>| r.map_err(|e| e.code());
        // Plaintext: refused in production, unbound in dev and test.
        assert_eq!(
            code(admit_control_forward(None, true, &voters, 1, &hold)),
            Err(tonic::Code::PermissionDenied)
        );
        assert_eq!(
            code(admit_control_forward(None, false, &voters, 1, &hold)),
            Ok(None)
        );
        // A voter's certificate binds to that voter.
        assert_eq!(
            code(admit_control_forward(
                Some("node-2.cluster"),
                true,
                &voters,
                1,
                &hold
            )),
            Ok(Some(2))
        );
        // Not a voter; and the leader's own identity.
        assert_eq!(
            code(admit_control_forward(
                Some("node-9.cluster"),
                true,
                &voters,
                1,
                &hold
            )),
            Err(tonic::Code::PermissionDenied)
        );
        assert_eq!(
            code(admit_control_forward(
                Some("node-1.cluster"),
                true,
                &voters,
                1,
                &hold
            )),
            Err(tonic::Code::PermissionDenied)
        );
        // A split names its caller as the new shard's leader, and no other.
        assert_eq!(
            code(admit_control_forward(
                Some("node-2.cluster"),
                true,
                &voters,
                1,
                &split(2)
            )),
            Ok(Some(2))
        );
        assert_eq!(
            code(admit_control_forward(
                Some("node-2.cluster"),
                true,
                &voters,
                1,
                &split(3)
            )),
            Err(tonic::Code::PermissionDenied)
        );
    }

    /// D41 at the handler: under the production profile a plaintext call is
    /// refused before anything else is consulted.
    #[tokio::test]
    async fn plaintext_submit_control_command_refused_in_production() {
        let (grpc, _shard) = fixture_with_log();
        let grpc = grpc.with_production_profile(true);
        let err = grpc
            .submit_control_command(Request::new(pb::SubmitControlCommandRequest {
                command_json: serde_json::to_vec(
                    &crate::cluster_control::ControlCommand::ReleaseRetentionHold {
                        hold_id: "h".into(),
                    },
                )
                .unwrap(),
                wait_for_voters: false,
            }))
            .await
            .expect_err("plaintext in production");
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err:?}");
    }

    /// Only forwarded commands cross `SubmitControlCommand`. A node
    /// certificate cannot commit an eviction or a placement policy.
    #[tokio::test]
    async fn submit_control_command_refuses_unforwardable_commands() {
        use crate::cluster_control::ControlCommand as C;
        use kiseki_common::ids::NodeId;
        let (grpc, _shard) = fixture_with_log();
        let refused = [
            C::SetNodeEvicted { node_id: NodeId(2) },
            C::SetNodeDraining {
                node_id: NodeId(2),
                draining: true,
            },
            C::SetClusterProfile {
                profile: "dev".into(),
            },
        ];
        for cmd in refused {
            let err = grpc
                .submit_control_command(Request::new(pb::SubmitControlCommandRequest {
                    command_json: serde_json::to_vec(&cmd).unwrap(),
                    wait_for_voters: false,
                }))
                .await
                .expect_err("refused");
            assert_eq!(err.code(), tonic::Code::PermissionDenied, "{cmd}: {err:?}");
        }
        // A forwarded command passes the check and then needs a control plane.
        let err = grpc
            .submit_control_command(Request::new(pb::SubmitControlCommandRequest {
                command_json: serde_json::to_vec(&C::ReleaseRetentionHold {
                    hold_id: "h".into(),
                })
                .unwrap(),
                wait_for_voters: false,
            }))
            .await
            .expect_err("no control plane");
        assert_eq!(err.code(), tonic::Code::FailedPrecondition, "{err:?}");
    }

    /// A node of an older version forwards a hold on the audit log's own, which would not be
    /// kept: the leader refuses it.
    #[tokio::test]
    async fn a_forwarded_hold_on_the_clusters_own_is_refused() {
        use crate::cluster_control::commands::{RetentionHoldRecord, RetentionHoldScope};
        use kiseki_common::ids::{NamespaceId, OrgId};
        let (grpc, _shard) = fixture_with_log();
        let ask = |scope| {
            let cmd = crate::cluster_control::ControlCommand::SetRetentionHold {
                hold_id: "h".into(),
                record: RetentionHoldRecord {
                    scope,
                    at_ms: 1,
                    ttl_seconds: 0,
                    reason: String::new(),
                },
            };
            grpc.submit_control_command(Request::new(pb::SubmitControlCommandRequest {
                command_json: serde_json::to_vec(&cmd).unwrap(),
                wait_for_voters: true,
            }))
        };
        let own = NamespaceId::AUDIT_SEGMENTS.0.to_string();
        for scope in [
            RetentionHoldScope::Org(OrgId::CLUSTER),
            RetentionHoldScope::Namespace(own),
        ] {
            let refused = ask(scope).await.expect_err("the cluster's own");
            assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{refused:?}");
        }
        let tenants = ask(RetentionHoldScope::Namespace("trials".into())).await;
        let refused = tenants.expect_err("no control plane");
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
    }

    /// The same at the handler. Sent again, a creation that committed is
    /// answered as one that exists, not as a misshapen one.
    #[tokio::test]
    async fn submit_control_command_admits_only_a_first_touch() {
        const NAMED: &str = "00000000-0000-0000-0000-0000000000ab";
        use crate::cluster_control::commands::{NamespaceFidelity, ShardRecord};
        use crate::cluster_control::ControlCommand as C;
        use kiseki_common::ids::{NodeId, OrgId};
        let listener = kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
        let peers = std::collections::BTreeMap::from([(1, "127.0.0.1:1".to_owned())]);
        let ctrl = crate::cluster_control::OpenRaftControlStore::new(
            1,
            &peers,
            None,
            &listener.registry(),
            Arc::new(crate::cluster_control::NoopApplyHook),
            true,
            None,
            None,
            None,
        )
        .await
        .expect("control store")
        .elected()
        .await;
        let ctrl = Arc::new(ctrl);
        let grpc_with = |audit: Arc<dyn kiseki_audit::AuditOps + Send + Sync>| StorageAdminGrpc {
            self_node_id: 1,
            cluster_control: Some(Arc::clone(&ctrl)),
            audit: Some(audit),
            ..StorageAdminGrpc::for_tests()
        };
        let audit = Arc::new(kiseki_audit::store::AuditLog::new());
        let grpc = grpc_with(Arc::clone(&audit) as _);
        let forward = |shards: &[u128]| {
            Request::new(pb::SubmitControlCommandRequest {
                command_json: serde_json::to_vec(&C::MakeNamespace {
                    namespace_id: NAMED.into(),
                    tenant_id: OrgId(uuid::Uuid::nil()),
                    shards: shards
                        .iter()
                        .map(|n| ShardRecord {
                            shard_id: ShardId(uuid::Uuid::from_u128(*n)),
                            range_start: [0; 32],
                            range_end: [0xff; 32],
                            leader_node: NodeId(1),
                            members: vec![NodeId(1)],
                        })
                        .collect(),
                    fidelity: NamespaceFidelity::default(),
                    rights: None,
                    name: Some(crate::cluster_control::rights::tests::sealed_settings(
                        OrgId(uuid::Uuid::nil()),
                    )),
                })
                .unwrap(),
                wait_for_voters: false,
            })
        };
        let err = grpc
            .submit_control_command(forward(&[50, 51]))
            .await
            .expect_err("two shards");
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err:?}");
        assert!(ctrl.state().namespace(NAMED).await.is_none());
        // D41 step 4: what the leader cannot record it does not propose.
        let err = grpc_with(Arc::new(kiseki_audit::testing::RefusingAudit))
            .submit_control_command(forward(&[50]))
            .await
            .expect_err("unrecorded");
        assert_eq!(err.code(), tonic::Code::Unavailable, "{err:?}");
        assert!(ctrl.state().namespace(NAMED).await.is_none());
        grpc.submit_control_command(forward(&[50]))
            .await
            .expect("a first touch");
        let seen = kiseki_audit::AuditOps::query(
            &*audit,
            &kiseki_audit::store::AuditQuery {
                tenant_id: Some(OrgId(uuid::Uuid::nil())),
                from: kiseki_common::ids::SequenceNumber(0),
                limit: 10,
                event_type: None,
            },
        );
        assert_eq!(seen.len(), 1, "{seen:?}");
        let of_it = format!("relayed: MakeNamespace(ns={NAMED}");
        assert!(seen[0].description.starts_with(&of_it));
        let err = grpc
            .submit_control_command(forward(&[50]))
            .await
            .expect_err("sent again");
        assert_eq!(err.code(), tonic::Code::AlreadyExists, "{err:?}");
    }

    /// D41 step 4: a relay record goes in the trail of the tenant the command
    /// is about, looked up here and not taken from the command.
    #[tokio::test]
    async fn a_relayed_command_is_recorded_for_the_tenant_it_is_about() {
        use crate::cluster_control::commands::{
            NamespaceFidelity, RetentionHoldRecord, RetentionHoldScope, ShardRecord,
        };
        use crate::cluster_control::ControlCommand as C;
        use kiseki_audit::event::AuditEventType::{AdminAction, PolicyChange};
        use kiseki_common::ids::{NodeId, OrgId};
        let owner = OrgId(uuid::Uuid::from_u128(7));
        let shard = ShardId(uuid::Uuid::from_u128(50));
        let state = crate::cluster_control::ControlStateMachine::new();
        let hold = |id: &str, ns: &str| C::SetRetentionHold {
            hold_id: id.into(),
            record: RetentionHoldRecord {
                scope: RetentionHoldScope::Namespace(ns.into()),
                at_ms: 1,
                ttl_seconds: 0,
                reason: "case 7".into(),
            },
        };
        let ns = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, b"trials").to_string();
        let asked = kiseki_control::iam::AccessRequest::new(
            "r1",
            "CN=ops",
            &owner.0.to_string(),
            kiseki_control::iam::AccessScope::Tenant,
            "",
            kiseki_control::iam::AccessLevel::ReadOnly,
            1,
        );
        for cmd in [
            C::CreateNamespace {
                namespace_id: ns,
                tenant_id: owner,
                shards: vec![ShardRecord {
                    shard_id: shard,
                    range_start: [0; 32],
                    range_end: [0xff; 32],
                    leader_node: NodeId(1),
                    members: vec![NodeId(1)],
                }],
                fidelity: NamespaceFidelity::default(),
            },
            hold("h1", "trials"),
            C::RecordAccessRequest {
                request: asked.clone(),
            },
        ] {
            state.apply_for_tests(&cmd).await;
        }
        let split = C::RecordSplit {
            // Not the shard's namespace.
            namespace_id: "somebody-elses".into(),
            source_shard_id: shard,
            new_shard_id: ShardId(uuid::Uuid::from_u128(51)),
            midpoint: [0x80; 32],
            new_leader: NodeId(1),
            new_members: vec![],
        };
        let answer = C::AnswerAccessRequest {
            request_id: "r1".into(),
            approve: true,
            at_ms: 1,
        };
        let release = |id: &str| C::ReleaseRetentionHold { hold_id: id.into() };
        let abandon = C::AbandonSplit {
            source_shard_id: shard,
            new_shard_id: ShardId(uuid::Uuid::from_u128(51)),
        };
        for (cmd, event, tenant) in [
            (split, AdminAction, Some(owner)),
            (abandon, AdminAction, Some(owner)),
            (hold("h2", "trials"), PolicyChange, Some(owner)),
            (hold("h2", "nowhere"), PolicyChange, None),
            (release("h1"), PolicyChange, Some(owner)),
            (release("h9"), PolicyChange, None),
            (
                C::RecordAccessRequest { request: asked },
                AdminAction,
                Some(owner),
            ),
            (answer, AdminAction, Some(owner)),
        ] {
            let (e, t, what) = relayed(&state, None, &cmd).await;
            assert_eq!((e, t), (event, tenant), "{what}");
        }
    }

    /// A storage node may forward a gateway's first touch, not a namespace
    /// with a layout or policy of its choosing, nor one over a used shard.
    #[tokio::test]
    async fn a_forwarded_namespace_creation_is_only_a_first_touch() {
        use crate::cluster_control::commands::{NamespaceFidelity, ShardRecord};
        use crate::cluster_control::ControlCommand as C;
        use kiseki_common::ids::{NodeId, OrgId};
        let state = crate::cluster_control::ControlStateMachine::new();
        let voters = [(1, "a:1".to_owned()), (2, "b:1".to_owned())];
        let shard = |n: u128| ShardRecord {
            shard_id: ShardId(uuid::Uuid::from_u128(n)),
            range_start: [0; 32],
            range_end: [0xff; 32],
            leader_node: NodeId(2),
            members: vec![NodeId(1), NodeId(2)],
        };
        let create = |shards: Vec<ShardRecord>, fidelity| C::MakeNamespace {
            namespace_id: "ns".into(),
            tenant_id: OrgId(uuid::Uuid::nil()),
            shards,
            fidelity,
            rights: None,
            name: Some(crate::cluster_control::rights::tests::sealed_settings(
                OrgId(uuid::Uuid::nil()),
            )),
        };
        let plain = NamespaceFidelity::default;
        first_touch_shape(&state, &voters, &create(vec![shard(50)], plain()))
            .await
            .expect("a first touch");
        let half = ShardRecord {
            range_end: [0x7f; 32],
            ..shard(50)
        };
        let elsewhere = ShardRecord {
            leader_node: NodeId(3),
            ..shard(50)
        };
        let on_a_stranger = ShardRecord {
            members: vec![NodeId(1), NodeId(3)],
            ..shard(50)
        };
        let read_only = NamespaceFidelity {
            read_only: true,
            ..plain()
        };
        // An operator's is made at their own node's leader, never forwarded.
        let mut unnamed = create(vec![shard(50)], plain());
        if let C::MakeNamespace { name, .. } = &mut unnamed {
            *name = None;
        }
        for (why, cmd) in [
            ("no shard", create(vec![], plain())),
            ("two shards", create(vec![shard(50), shard(51)], plain())),
            ("half the range", create(vec![half], plain())),
            ("an unknown leader", create(vec![elsewhere], plain())),
            ("an unknown member", create(vec![on_a_stranger], plain())),
            ("a policy", create(vec![shard(50)], read_only)),
            // The bootstrap shard is in use from the start.
            ("a used shard", create(vec![shard(1)], plain())),
            ("no name", unnamed),
        ] {
            let err = first_touch_shape(&state, &voters, &cmd)
                .await
                .expect_err(why);
            assert_eq!(err.code(), tonic::Code::PermissionDenied, "{why}: {err:?}");
        }
    }

    /// The classification itself, for every command (review: a table, so
    /// a re-admitted bypass or a refused forward fails here, not only in
    /// Tier 2). The `match` being exhaustive forces a new command to be
    /// classified; this pins that the classification is right.
    #[test]
    #[allow(clippy::too_many_lines)] // one table row per ControlCommand variant
    fn every_command_is_classified_for_forwarding() {
        use crate::cluster_control::commands::{RetentionHoldRecord, RetentionHoldScope};
        use crate::cluster_control::ControlCommand as C;
        use kiseki_common::ids::{NodeId, OrgId};
        let some_rights =
            crate::cluster_control::rights::tests::sealed_settings(OrgId(uuid::Uuid::from_u128(1)));
        let sid = |n| ShardId(uuid::Uuid::from_u128(n));
        let ns = || "ns".to_owned();
        // (command, forwardable)
        let table = [
            (
                C::CreateNamespace {
                    namespace_id: ns(),
                    tenant_id: OrgId(uuid::Uuid::nil()),
                    shards: Vec::new(),
                    fidelity: crate::cluster_control::commands::NamespaceFidelity::default(),
                },
                false,
            ),
            (
                C::MakeNamespace {
                    namespace_id: ns(),
                    tenant_id: OrgId(uuid::Uuid::nil()),
                    shards: Vec::new(),
                    fidelity: crate::cluster_control::commands::NamespaceFidelity::default(),
                    rights: Some(some_rights.clone()),
                    name: Some(some_rights.clone()),
                },
                true,
            ),
            (
                C::RecordSplit {
                    namespace_id: ns(),
                    source_shard_id: sid(1),
                    new_shard_id: sid(2),
                    midpoint: [0x7f; 32],
                    new_leader: NodeId(1),
                    new_members: Vec::new(),
                },
                true,
            ),
            (
                C::RecordMerge {
                    number: 1,
                    lower_shard_id: sid(1),
                    upper_shard_id: sid(2),
                },
                true,
            ),
            (
                C::PrepareMerge {
                    lower_shard_id: sid(1),
                    upper_shard_id: sid(2),
                },
                true,
            ),
            (
                C::UpsertNodeInventory {
                    node_id: NodeId(1),
                    inventory: kiseki_common::NodeDeviceInventory::default(),
                },
                false,
            ),
            (
                C::SetPlacementPolicy {
                    policy: kiseki_common::PlacementPolicy::default(),
                    at_ms: 0,
                },
                false,
            ),
            (
                C::SetWorkloadParams {
                    params: kiseki_common::WorkloadParams::default(),
                    at_ms: 0,
                },
                false,
            ),
            (C::SetNodeEvicted { node_id: NodeId(2) }, false),
            (
                C::SetNodeDraining {
                    node_id: NodeId(2),
                    draining: true,
                },
                false,
            ),
            (
                C::SetRetentionHold {
                    hold_id: "h".into(),
                    record: RetentionHoldRecord {
                        scope: RetentionHoldScope::Namespace(ns()),
                        at_ms: 0,
                        ttl_seconds: 0,
                        reason: String::new(),
                    },
                },
                true,
            ),
            (
                C::ReleaseRetentionHold {
                    hold_id: "h".into(),
                },
                true,
            ),
            (
                C::RecordAccessRequest {
                    request: kiseki_control::iam::AccessRequest::new(
                        "r",
                        "CN=alice",
                        "t",
                        kiseki_control::iam::AccessScope::Tenant,
                        "",
                        kiseki_control::iam::AccessLevel::ReadOnly,
                        1,
                    ),
                },
                true,
            ),
            (
                C::AnswerAccessRequest {
                    request_id: "r".into(),
                    approve: true,
                    at_ms: 0,
                },
                true,
            ),
            (
                C::SetClusterProfile {
                    profile: "dev".into(),
                },
                false,
            ),
            (
                C::RecordTenantTags {
                    tenant_id: OrgId(uuid::Uuid::from_u128(1)),
                    tags: Vec::new(),
                },
                false,
            ),
            (
                C::SetReadStaleness {
                    namespace_id: "ns".into(),
                    max_age_ms: None,
                },
                false,
            ),
            (
                C::RecordAccessKey {
                    tenant_id: OrgId(uuid::Uuid::from_u128(1)),
                    id: "KS".into(),
                    issued_ms: 1,
                },
                false,
            ),
            (
                C::RevokeAccessKey {
                    tenant_id: OrgId(uuid::Uuid::from_u128(1)),
                    id: "KS".into(),
                },
                false,
            ),
            (
                C::SetNamespaceRights {
                    tenant_id: OrgId(uuid::Uuid::from_u128(1)),
                    namespace_id: kiseki_common::ids::NamespaceId(uuid::Uuid::from_u128(2)),
                    replaces: None,
                    rights: some_rights.clone(),
                },
                false,
            ),
            (
                C::SetTenantRights {
                    tenant_id: OrgId(uuid::Uuid::from_u128(1)),
                    replaces: None,
                    rights: some_rights.clone(),
                },
                false,
            ),
            (
                C::SetTenantProviders {
                    tenant_id: OrgId(uuid::Uuid::from_u128(1)),
                    replaces: None,
                    providers: some_rights.clone(),
                },
                false,
            ),
            (
                C::SetTenantServices {
                    tenant_id: OrgId(uuid::Uuid::from_u128(1)),
                    replaces: None,
                    providers: some_rights,
                    services: Vec::new(),
                },
                false,
            ),
            (
                C::ProposeForcedRemoval {
                    request: crate::cluster_control::forced::ForcedRequest {
                        node: NodeId(3),
                        reason: "burnt".into(),
                        proposer: "CN=ada".into(),
                        at_ms: 1,
                        shards: std::collections::BTreeMap::new(),
                        beyond_help: std::collections::BTreeSet::new(),
                    },
                },
                false,
            ),
            (
                C::AnswerForcedRemoval {
                    number: 1,
                    admin: "CN=bob".into(),
                    approve: true,
                    at_ms: 1,
                },
                false,
            ),
            (
                C::SetLongestPin {
                    tenant_id: OrgId(uuid::Uuid::from_u128(1)),
                    namespace: kiseki_common::ids::NamespaceId(uuid::Uuid::from_u128(1)),
                    longest_ms: None,
                },
                false,
            ),
            (
                C::SetOperationRecords {
                    tenant_id: OrgId(uuid::Uuid::from_u128(1)),
                    change: kiseki_control::operation_records::RecordsChange::Reads(false),
                },
                false,
            ),
            (
                C::PrepareSplit {
                    namespace_id: ns(),
                    source_shard_id: sid(1),
                    new_shard_id: sid(2),
                    midpoint: [0x7f; 32],
                    new_leader: NodeId(1),
                    new_members: Vec::new(),
                },
                true,
            ),
            (
                C::AbandonSplit {
                    source_shard_id: sid(1),
                    new_shard_id: sid(2),
                },
                true,
            ),
            (
                C::AbandonMerge {
                    number: 1,
                    lower_shard_id: sid(1),
                    upper_shard_id: sid(2),
                },
                true,
            ),
        ];
        assert_eq!(table.len(), 30, "one row per ControlCommand variant");
        // The Raft log is postcard: a variant is its position, so a moved one
        // misreads every entry written before.
        let mut positions: Vec<(u8, String)> = table
            .iter()
            .map(|(cmd, _)| {
                let name = format!("{cmd:?}");
                let name = name.split([' ', '{']).next().unwrap_or_default();
                (postcard::to_stdvec(cmd).unwrap()[0], name.to_owned())
            })
            .collect();
        positions.sort();
        let want = [
            "CreateNamespace",
            "RecordSplit",
            "RecordMerge",
            "PrepareMerge",
            "UpsertNodeInventory",
            "SetPlacementPolicy",
            "SetWorkloadParams",
            "SetNodeEvicted",
            "SetNodeDraining",
            "SetRetentionHold",
            "ReleaseRetentionHold",
            "SetClusterProfile",
            "RecordAccessRequest",
            "AnswerAccessRequest",
            "RecordTenantTags",
            "SetReadStaleness",
            "PrepareSplit",
            "AbandonSplit",
            "AbandonMerge",
            "RecordAccessKey",
            "RevokeAccessKey",
            "SetNamespaceRights",
            "SetTenantRights",
            "MakeNamespace",
            "SetTenantProviders",
            "SetTenantServices",
            "ProposeForcedRemoval",
            "AnswerForcedRemoval",
            "SetOperationRecords",
            "SetLongestPin",
        ];
        let want: Vec<(u8, String)> = (0u8..).zip(want.map(str::to_owned)).collect();
        assert_eq!(positions, want);
        for (cmd, may) in &table {
            assert_eq!(forwardable(cmd), *may, "{cmd}");
        }
    }

    #[tokio::test]
    async fn submit_control_command_with_a_malformed_command_is_invalid() {
        let (grpc, _shard) = fixture_with_log();
        let err = grpc
            .submit_control_command(Request::new(pb::SubmitControlCommandRequest {
                command_json: b"{}".to_vec(),
                wait_for_voters: false,
            }))
            .await
            .expect_err("malformed");
        assert_eq!(err.code(), tonic::Code::InvalidArgument, "{err:?}");
    }

    #[tokio::test]
    async fn submit_control_command_without_control_plane_is_refused() {
        // A node with no control-plane Raft group cannot commit a control
        // command, and must say so rather than report success. (The
        // forwarding path is exercised end to end by the multi-node
        // scenario "SplitShard succeeds when the source shard's leader
        // does not lead the control plane".)
        let (grpc, _shard) = fixture_with_log();
        let err = grpc
            .submit_control_command(Request::new(pb::SubmitControlCommandRequest {
                command_json: serde_json::to_vec(
                    &crate::cluster_control::ControlCommand::ReleaseRetentionHold {
                        hold_id: "h".into(),
                    },
                )
                .unwrap(),
                wait_for_voters: false,
            }))
            .await
            .expect_err("no control plane: must be refused");
        assert_eq!(err.code(), tonic::Code::FailedPrecondition, "{err:?}");
    }

    /// D38b S3d: without a handler the node says it has no audit group;
    /// with one, a plaintext caller (no certificate) is refused, never
    /// admitted unbound as `SubmitControlCommand` once did.
    #[tokio::test]
    async fn forward_audit_event_needs_a_handler_and_a_client_certificate() {
        struct NoSink;
        #[async_trait::async_trait]
        impl crate::audit_forward::AuditForwardSink for NoSink {
            async fn current_leader(&self) -> Option<u64> {
                Some(1)
            }
            fn voters(&self) -> Vec<(u64, String)> {
                vec![(1, "n1.example.org:9100".into())]
            }
            async fn append_from(
                &self,
                _: crate::audit_forward::ForwardOrigin,
                _: u64,
                _: u64,
                _: kiseki_audit::event::AuditEvent,
            ) -> Result<crate::audit_forward::Appended, crate::audit_forward::SinkError>
            {
                Ok(crate::audit_forward::Appended::Applied)
            }
        }
        let req = || Request::new(pb::ForwardAuditEventRequest::default());
        let (grpc, _shard) = fixture_with_log();
        let err = grpc.forward_audit_event(req()).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::FailedPrecondition, "{err:?}");
        let grpc = grpc.with_audit_forward(Arc::new(
            crate::audit_forward::AuditForwardHandler::new(Arc::new(NoSink), 1, true),
        ));
        let err = grpc.forward_audit_event(req()).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err:?}");
    }

    /// ADR-025, 2026-12-22 amendment: a keyserver certificate passes the
    /// guard for `ForwardAuditEvent`, since 2026-12-29 for `TenantRetention`,
    /// and for no other RPC of the service. Nobody else may ask the latter.
    #[test]
    fn a_keyserver_certificate_may_record_and_ask_what_is_retained_only() {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.subject_alt_names = vec![rcgen::SanType::URI(
            rcgen::string::Ia5String::try_from("spiffe://cluster/keyserver/ks-1").unwrap(),
        )];
        let key = rcgen::KeyPair::generate().unwrap();
        let ks = params.self_signed(&key).unwrap().der().to_vec();
        for rpc in proto_rpcs() {
            assert_eq!(
                authorize(Some(&ks), &rpc).is_ok(),
                [FORWARD_AUDIT_EVENT, TENANT_RETENTION].contains(&rpc.as_str()),
                "{rpc}"
            );
        }
    }

    /// ADR-025, amendments of 2026-12-20 and 2026-12-28: the guard admits fabric node
    /// certificates for what goes into the audit log, and no operator role.
    #[test]
    fn what_goes_into_the_audit_log_comes_from_fabric_nodes_only() {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.subject_alt_names = vec![rcgen::SanType::URI(
            rcgen::string::Ia5String::try_from("spiffe://cluster/fabric/n2.example.org").unwrap(),
        )];
        let key = rcgen::KeyPair::generate().unwrap();
        let node = params.self_signed(&key).unwrap().der().to_vec();
        for rpc in [FORWARD_AUDIT_EVENT, OPERATION_RECORDS] {
            assert!(authorize(Some(&node), rpc).is_ok());
            for role in ["admin", "sre-on-call", "sre-incident-response"] {
                let refused = authorize(Some(&role_cert("ops-alice", role)), rpc);
                assert_eq!(
                    refused.unwrap_err().code(),
                    Code::PermissionDenied,
                    "{role}"
                );
            }
            assert!(proto_rpcs().iter().any(|r| r == rpc));
        }
    }

    /// Only the control plane may change what a shard's range is.
    #[tokio::test]
    async fn merge_shards_needs_a_control_plane() {
        let (grpc, _) = fixture_with_log();
        let err = grpc
            .merge_shards(Request::new(pb::MergeShardsRequest {
                left_shard_id: uuid::Uuid::from_u128(1).to_string(),
                right_shard_id: uuid::Uuid::from_u128(2).to_string(),
            }))
            .await
            .expect_err("no control plane");
        assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    }

    /// I-L14: as for a split, the logs decide a merge and not the node that
    /// says how it went. The caller hears that it was given up.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one control plane, to start it once
    async fn a_forwarded_outcome_of_a_merge_is_the_one_in_the_logs() {
        use crate::cluster_control::commands::{NamespaceFidelity, ShardRecord};
        use crate::cluster_control::{ControlCommand as C, OpenRaftControlStore};
        use kiseki_audit::store::AuditOps;
        use kiseki_common::ids::{NodeId, OrgId};
        let sid = |n| ShardId(uuid::Uuid::from_u128(n));
        let (lower, upper) = (sid(10), sid(11));
        let listener = kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
        let registry = listener.registry();
        let peers = std::collections::BTreeMap::from([(1, "127.0.0.1:1".to_owned())]);
        let ctrl = OpenRaftControlStore::new(
            1,
            &peers,
            None,
            &registry,
            Arc::new(crate::cluster_control::NoopApplyHook),
            true,
            None,
            None,
            None,
        );
        let ctrl = Arc::new(ctrl.await.expect("control store").elected().await);
        let edges = [[0; 32], [0x40; 32], [0x80; 32], [0xff; 32]];
        let shards = edges.windows(2).zip([lower, upper, sid(12)]);
        let shards = shards.map(|(range, shard_id)| ShardRecord {
            shard_id,
            range_start: range[0],
            range_end: range[1],
            leader_node: NodeId(1),
            members: vec![NodeId(1)],
        });
        let create = C::CreateNamespace {
            namespace_id: "ns".into(),
            tenant_id: OrgId(uuid::Uuid::nil()),
            shards: shards.collect(),
            fidelity: NamespaceFidelity::default(),
        };
        ctrl.submit(create).await.expect("namespace");
        let store = Arc::new(kiseki_log::RaftShardStore::new(
            1,
            std::collections::BTreeMap::new(),
            None,
        ));
        for shard in [lower, upper] {
            let config = kiseki_log::ShardConfig::default();
            store.create_shard(shard, OrgId(uuid::Uuid::nil()), NodeId(1), config, None);
        }
        let serve = |audit| {
            let grpc = StorageAdminGrpc {
                self_node_id: 1,
                cluster_control: Some(Arc::clone(&ctrl)),
                raft_store: Some(Arc::clone(&store)),
                ..StorageAdminGrpc::for_tests()
            };
            grpc.with_audit(audit)
        };
        // The shard above can be named first.
        let request = || {
            Request::new(pb::MergeShardsRequest {
                left_shard_id: upper.0.to_string(),
                right_shard_id: lower.0.to_string(),
            })
        };
        // I-A7: what cannot be recorded is not reserved.
        let unrecorded = serve(Arc::new(kiseki_audit::testing::RefusingAudit));
        let err = unrecorded.merge_shards(request()).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unavailable);
        assert_eq!(ctrl.state().prepared_merge(lower).await, None);

        let audit = Arc::new(kiseki_audit::store::AuditLog::new());
        let grpc = serve(Arc::clone(&audit) as _);
        let forward = async |cmd: &C| {
            let request = pb::SubmitControlCommandRequest {
                command_json: serde_json::to_vec(cmd).unwrap(),
                wait_for_voters: false,
            };
            let answer = grpc.submit_control_command(Request::new(request)).await;
            answer.err().map(|e| e.code())
        };
        let asked = grpc.merge_shards(request());
        let decided = async {
            let merge = loop {
                if let Some(merge) = ctrl.state().prepared_merge(lower).await {
                    break merge;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            };
            let unavailable = Some(tonic::Code::Unavailable);
            assert_eq!(forward(&merge.abandon()).await, unavailable, "not decided");
            assert_eq!(forward(&merge.record()).await, unavailable, "not joined");
            assert_eq!(
                ctrl.state().prepared_merge(lower).await.as_ref(),
                Some(&merge)
            );
            let later = C::RecordMerge {
                number: merge.number + 100,
                lower_shard_id: lower,
                upper_shard_id: upper,
            };
            assert_eq!(
                forward(&later).await,
                unavailable,
                "it can still be reserved"
            );

            store.initialize_shard_async(lower).await.expect("members");
            while store.abort_split(lower, merge.number).await.is_err() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            assert_eq!(forward(&merge.record()).await, unavailable, "ruled out");
            assert_eq!(forward(&merge.abandon()).await, None);
            assert_eq!(forward(&merge.abandon()).await, None, "a repetition");
            let refused = Some(tonic::Code::FailedPrecondition);
            assert_eq!(forward(&merge.record()).await, refused, "given up");
        };
        let decided = tokio::time::timeout(std::time::Duration::from_secs(30), decided);
        let (answer, decided) = tokio::join!(asked, decided);
        decided.expect("in time");
        assert_eq!(answer.unwrap_err().code(), tonic::Code::Aborted);
        let trail = audit.query(&kiseki_audit::store::AuditQuery {
            tenant_id: Some(OrgId(uuid::Uuid::nil())),
            from: kiseki_common::ids::SequenceNumber(0),
            limit: 100,
            event_type: None,
        });
        let first = trail.into_iter().next().expect("a record").description;
        let request = format!("MergeShards {} into {}: requested", lower.0, upper.0);
        assert_eq!(first.into_string(), request);
        assert_eq!(ctrl.state().namespace("ns").await.unwrap().shards.len(), 3);
        // Its runtime must not end in async code.
        std::mem::forget(store);
    }

    // -- W7 (Streaming) — landed --

    use tokio_stream::StreamExt as _;

    fn fixture_with_streams() -> (StorageAdminGrpc, crate::event_streams::EventStreams) {
        let streams = crate::event_streams::EventStreams::new();
        let grpc = StorageAdminGrpc::for_tests().with_event_streams(streams.clone());
        (grpc, streams)
    }

    #[tokio::test]
    async fn device_health_subscribers_see_published_event() {
        let (grpc, streams) = fixture_with_streams();
        let resp = grpc
            .device_health(Request::new(pb::DeviceHealthRequest {
                device_id: String::new(),
            }))
            .await
            .expect("ok");
        let mut s = resp.into_inner();
        // Publish on a background task so the receive doesn't
        // race the subscribe — broadcast subscribers only see
        // events published AFTER subscribe.
        let publisher = streams.device_health.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            publisher.publish(pb::DeviceHealthEvent {
                device_id: "dev-x".into(),
                event: "io_error".into(),
                detail: "bad sector".into(),
                at: "ms:0".into(),
            });
        });
        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), s.next())
            .await
            .expect("timeout")
            .expect("end of stream")
            .expect("err");
        assert_eq!(ev.device_id, "dev-x");
    }

    #[tokio::test]
    async fn device_health_filter_drops_other_devices() {
        let (grpc, streams) = fixture_with_streams();
        let resp = grpc
            .device_health(Request::new(pb::DeviceHealthRequest {
                device_id: "dev-target".into(),
            }))
            .await
            .expect("ok");
        let mut s = resp.into_inner();
        let publisher = streams.device_health.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            publisher.publish(pb::DeviceHealthEvent {
                device_id: "dev-other".into(),
                event: "online".into(),
                detail: String::new(),
                at: "ms:0".into(),
            });
            publisher.publish(pb::DeviceHealthEvent {
                device_id: "dev-target".into(),
                event: "offline".into(),
                detail: String::new(),
                at: "ms:0".into(),
            });
        });
        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), s.next())
            .await
            .expect("timeout")
            .expect("end of stream")
            .expect("err");
        // Filter should have dropped dev-other; the next event is
        // the dev-target one.
        assert_eq!(ev.device_id, "dev-target");
    }

    #[tokio::test]
    async fn device_health_without_dep_returns_failed_precondition() {
        let r = fixture_empty()
            .device_health(Request::new(pb::DeviceHealthRequest::default()))
            .await;
        // Stream Response doesn't implement Debug; map err early
        // so assert_eq has something to format.
        let err = r.map(|_| ()).expect_err("err");
        assert_eq!(err.code(), Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn io_stats_subscribers_see_published_event() {
        let (grpc, streams) = fixture_with_streams();
        let resp = grpc
            .io_stats(Request::new(pb::IoStatsRequest {
                sample_interval_ms: 1000,
            }))
            .await
            .expect("ok");
        let mut s = resp.into_inner();
        let publisher = streams.io_stats.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            publisher.publish(pb::IoStatsEvent {
                sampled_at: "1970-01-01T00:00:00Z".into(),
                reads_per_sec: 100,
                writes_per_sec: 200,
                read_bytes_per_sec: 1024 * 100,
                write_bytes_per_sec: 1024 * 200,
                pool_stats: vec![],
            });
        });
        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), s.next())
            .await
            .expect("timeout")
            .expect("end of stream")
            .expect("err");
        assert_eq!(ev.reads_per_sec, 100);
        assert_eq!(ev.writes_per_sec, 200);
    }

    #[tokio::test]
    async fn io_stats_without_dep_returns_failed_precondition() {
        let r = fixture_empty()
            .io_stats(Request::new(pb::IoStatsRequest::default()))
            .await;
        let err = r.map(|_| ()).expect_err("err");
        assert_eq!(err.code(), Code::FailedPrecondition);
    }

    // -- Cardinality cross-checks --

    /// Mechanical guard: `storage_admin.proto` must declare exactly
    /// 27 rpcs. ADR-025 §"Admin API surface" lists 25; ADR-034
    /// adds `MergeShards`; the split escalation (2026-12-15, option 1)
    /// adds the internal, node-to-node `SubmitControlCommand`; D38b S3d
    /// adds the internal `ForwardAuditEvent` (28); ADR-059 D2 adds the internal
    /// `RefreshProviderKeys` (29) and D9 the internal `ChangePolicyFor` (30); ADR-047
    /// R3-13 adds `ProposeForcedRemoval`, `AnswerForcedRemoval` and
    /// `ListForcedRemovals`, and the internal `MissingVoters` and
    /// `ForcedRemovalHolds` (35).
    #[test]
    fn proto_declares_exactly_37_rpcs() {
        let proto_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent() // crates/
            .unwrap()
            .parent() // workspace root
            .unwrap()
            .join("specs/architecture/proto/kiseki/v1/storage_admin.proto");
        let src = std::fs::read_to_string(&proto_path).expect("read storage_admin.proto");
        let rpc_count = src
            .lines()
            .map(str::trim_start)
            .filter(|line| line.starts_with("rpc "))
            .count();
        assert_eq!(
            rpc_count, 37,
            "storage_admin.proto must declare exactly 37 RPCs; found {rpc_count}",
        );
    }

    /// Mechanical guard: total RPC test coverage in this module
    /// must equal 27 (one test per RPC, regardless of whether the
    /// test asserts a real impl or `_unimplemented_until_w*`).
    /// Catches the case where a workstream lands an impl but its
    /// scaffolding test is removed without a real-impl test
    /// taking its place.
    #[test]
    fn rpc_test_coverage_is_complete() {
        let this_file = include_str!("storage_admin.rs");
        // Count tests that target an RPC. RPC tests live in functions
        // whose names match an RPC name (snake_case) followed by
        // either `_unimplemented_until_w*` OR a real-behavior suffix.
        // The registry of which suffix corresponds to which RPC
        // lives below — when adding an RPC test, add its name here.
        let rpc_name_substrings: &[&str] = &[
            "list_devices",
            "get_device",
            "add_device",
            "remove_device",
            "evacuate_device",
            "cancel_evacuation",
            "list_pools",
            "get_pool",
            "create_pool",
            "set_pool_durability",
            "set_pool_thresholds",
            "rebalance_pool",
            "get_tuning_params",
            "set_tuning_params",
            "cluster_status",
            "pool_status",
            "device_health",
            "io_stats",
            "list_shards",
            "get_shard",
            "split_shard",
            "merge_shards",
            "set_shard_maintenance",
            "trigger_scrub",
            "repair_chunk",
            "list_repairs",
            "submit_control_command",
        ];
        assert_eq!(
            rpc_name_substrings.len(),
            27,
            "RPC name list must enumerate exactly 27",
        );
        for rpc in rpc_name_substrings {
            let covered = this_file
                .lines()
                .map(str::trim_start)
                .any(|l| l.starts_with("async fn ") && l.contains(rpc));
            assert!(
                covered,
                "RPC `{rpc}` has no test fn matching it in this module",
            );
        }
    }

    // -- Tracing + metrics observability --

    /// Build a fixture with a real Prometheus counter wired so tests
    /// can assert on `(rpc, outcome)` label-set increments.
    fn fixture_with_counter() -> (StorageAdminGrpc, Arc<IntCounterVec>) {
        let counter = Arc::new(
            IntCounterVec::new(
                prometheus::Opts::new("kiseki_storage_admin_calls_total_test", "test counter"),
                &["rpc", "outcome"],
            )
            .expect("metric"),
        );
        let (mut grpc, _) = fixture_with_pools();
        grpc = grpc.with_metrics(Arc::clone(&counter));
        (grpc, counter)
    }

    fn counter_value(c: &IntCounterVec, rpc: &str, outcome: &str) -> u64 {
        c.with_label_values(&[rpc, outcome]).get()
    }

    #[tokio::test]
    async fn metrics_increment_on_ok_outcome() {
        let (grpc, counter) = fixture_with_counter();
        grpc.list_pools(Request::new(pb::ListPoolsRequest::default()))
            .await
            .expect("ok");
        assert_eq!(
            counter_value(&counter, "StorageAdminService.ListPools", "ok"),
            1,
        );
    }

    #[tokio::test]
    async fn metrics_increment_on_client_error_outcome() {
        let (grpc, counter) = fixture_with_counter();
        // Empty pool_name → InvalidArgument → "client_error" bucket.
        let r = grpc
            .get_pool(Request::new(pb::GetPoolRequest {
                pool_name: String::new(),
            }))
            .await;
        assert!(r.is_err());
        assert_eq!(
            counter_value(&counter, "StorageAdminService.GetPool", "client_error"),
            1,
        );
    }

    #[tokio::test]
    async fn metrics_increment_on_not_found_outcome() {
        let (grpc, counter) = fixture_with_counter();
        let r = grpc
            .get_pool(Request::new(pb::GetPoolRequest {
                pool_name: "no-such-pool".into(),
            }))
            .await;
        assert!(r.is_err());
        assert_eq!(
            counter_value(&counter, "StorageAdminService.GetPool", "client_error"),
            1,
        );
    }

    #[test]
    fn metrics_increment_on_unimplemented_outcome_via_unimpl_helper() {
        // Post-W7 every RPC is implemented, so no live RPC routes
        // through `unimpl()`. Test the helper directly to keep
        // coverage of the `unimplemented` outcome bucket — future
        // PRs that re-introduce a stub will fail this guard if
        // they don't go through `self.unimpl(...)`.
        let counter = Arc::new(
            IntCounterVec::new(
                prometheus::Opts::new("kiseki_storage_admin_unimpl_test", "test"),
                &["rpc", "outcome"],
            )
            .expect("metric"),
        );
        let grpc = StorageAdminGrpc::for_tests().with_metrics(Arc::clone(&counter));
        let _ = grpc.unimpl("StorageAdminService.SomeFutureRpc", "WX", "not yet");
        assert_eq!(
            counter_value(
                &counter,
                "StorageAdminService.SomeFutureRpc",
                "unimplemented",
            ),
            1,
        );
    }

    #[tokio::test]
    async fn metrics_increment_on_failed_precondition_outcome() {
        // chunk_store dep not wired → FailedPrecondition → client_error.
        let counter = Arc::new(
            IntCounterVec::new(
                prometheus::Opts::new("kiseki_storage_admin_test2", "test"),
                &["rpc", "outcome"],
            )
            .expect("metric"),
        );
        let grpc = StorageAdminGrpc::for_tests().with_metrics(Arc::clone(&counter));
        let r = grpc
            .list_pools(Request::new(pb::ListPoolsRequest::default()))
            .await;
        assert!(r.is_err());
        assert_eq!(
            counter_value(&counter, "StorageAdminService.ListPools", "client_error"),
            1,
        );
    }

    #[test]
    fn outcome_classifier_buckets_status_codes_correctly() {
        assert_eq!(
            StorageAdminGrpc::outcome_for(&Status::invalid_argument("x")),
            "client_error",
        );
        assert_eq!(
            StorageAdminGrpc::outcome_for(&Status::not_found("x")),
            "client_error",
        );
        assert_eq!(
            StorageAdminGrpc::outcome_for(&Status::failed_precondition("x")),
            "client_error",
        );
        assert_eq!(
            StorageAdminGrpc::outcome_for(&Status::unimplemented("x")),
            "unimplemented",
        );
        assert_eq!(
            StorageAdminGrpc::outcome_for(&Status::internal("x")),
            "server_error",
        );
        assert_eq!(
            StorageAdminGrpc::outcome_for(&Status::unavailable("x")),
            "server_error",
        );
    }

    #[tokio::test]
    async fn handler_without_metrics_dep_runs_silently() {
        // No `with_metrics` → record_outcome must no-op, not panic.
        let (grpc, _) = fixture_with_pools();
        // (no .with_metrics() so calls_total stays None)
        grpc.list_pools(Request::new(pb::ListPoolsRequest::default()))
            .await
            .expect("ok");
    }

    /// Mechanical guard: every implemented (non-`unimpl`) RPC body
    /// must invoke either `with_obs(...)` (unary RPCs) or call
    /// `kiseki_tracing::span(...)` + `record_outcome(...)` inline
    /// (streaming RPCs, where the closure pattern doesn't compose
    /// with the `Response<Stream>` return type). The unimplemented
    /// stubs go through `self.unimpl(...)` which bumps the counter
    /// itself, so they're covered without either.
    #[test]
    fn every_implemented_rpc_uses_with_obs() {
        let src = include_str!("storage_admin.rs");
        let implemented: &[&str] = &[
            // ADR-025 W2 — read-only.
            "list_devices",
            "get_device",
            "list_pools",
            "get_pool",
            "cluster_status",
            "pool_status",
            "list_shards",
            "get_shard",
            "list_repairs",
            // ADR-025 W3 — TuningParams.
            "get_tuning_params",
            "set_tuning_params",
            // ADR-025 W4 — simple mutations.
            "set_shard_maintenance",
            "cancel_evacuation",
            "trigger_scrub",
            "repair_chunk",
            // ADR-025 W5 — pool/device/shard mutations.
            "add_device",
            "remove_device",
            "evacuate_device",
            "create_pool",
            "set_pool_durability",
            "set_pool_thresholds",
            "rebalance_pool",
            "split_shard",
            "merge_shards",
            // ADR-025 W7 — streaming (uses inline pattern).
            "device_health",
            "io_stats",
        ];
        for rpc in implemented {
            // Locate the `async fn <rpc>` line, then look ahead a
            // bounded number of lines for either the `with_obs`
            // pattern OR the inline `kiseki_tracing::span` +
            // `record_outcome` pattern.
            let lines: Vec<&str> = src.lines().collect();
            let idx = lines
                .iter()
                .position(|l| l.trim_start().starts_with(&format!("async fn {rpc}(")))
                .unwrap_or_else(|| panic!("no `async fn {rpc}(` in storage_admin.rs"));
            let window = &lines[idx..(idx + 30).min(lines.len())];
            let uses_with_obs = window.iter().any(|l| l.contains("self.with_obs("));
            let uses_inline = window.iter().any(|l| l.contains("kiseki_tracing::span"))
                && window.iter().any(|l| l.contains("record_outcome"));
            assert!(
                uses_with_obs || uses_inline,
                "RPC `{rpc}` body must invoke `self.with_obs(...)` OR \
                 `kiseki_tracing::span(...)` + `record_outcome(...)` \
                 for tracing + metrics",
            );
        }
    }
}
