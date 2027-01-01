//! Prometheus metrics registry and HTTP endpoint.
//!
//! Exposes `/metrics` (Prometheus text format) and `/health` (200 OK)
//! on a dedicated HTTP port (default 9090).

use std::collections::BTreeSet;
use std::net::SocketAddr;

use axum::routing::get;
use axum::Router;
use kiseki_block::{DeviceUsage, StorageTier};
use prometheus::{
    Encoder, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, Opts,
    Registry, TextEncoder,
};

/// Application-wide metrics registry.
///
/// Created once at server boot and shared via `Arc` across all
/// subsystems. Each subsystem records into its own metrics.
#[derive(Clone)]
#[allow(dead_code)] // Fields used incrementally as subsystems wire in metrics
pub struct KisekiMetrics {
    pub(crate) registry: Registry,

    // --- Raft ---
    /// Raft commit latency in seconds.
    pub raft_commit_latency: HistogramVec,
    /// Total Raft entries applied.
    pub raft_entries_total: IntCounter,

    // --- Chunk ---
    /// Chunk bytes written.
    pub chunk_write_bytes: IntCounter,
    /// Chunk bytes read.
    pub chunk_read_bytes: IntCounter,
    /// EC encode latency in seconds.
    pub chunk_ec_encode_latency: HistogramVec,
    /// `PersistentChunkStore::write_chunk` per-phase latency. Phases:
    /// `dedup_check` (`HashMap` lookup + refcount path), `extent_io`
    /// (alloc + `device.write` per extent — includes per-extent CRC),
    /// `save_meta` (full-state JSON rewrite + atomic rename),
    /// `device_sync` (`flush_bitmap` + `sync_all`). Wired into
    /// `PersistentChunkStore::set_write_phase_metric` from runtime.
    /// The 2026-05-04 perf sweep removed the bit-loop CRC bottleneck
    /// (~36 ms → ~3 ms on 16 MiB) but left ~14 ms unaccounted for in
    /// the receiver-side `write_chunk`; this histogram splits that.
    pub chunk_persistent_write_phase_duration: HistogramVec,

    // --- Gateway ---
    /// S3/NFS request count by method and status.
    pub gateway_requests_total: IntCounterVec,
    /// Gateway request duration in seconds.
    pub gateway_request_duration: HistogramVec,
    /// GET-path phase latency histogram. Labels:
    /// `phase` ∈ {`composition_lookup`, `chunk_fetch`, `decrypt`}.
    /// Wired into `InMemoryGateway` via `set_phase_duration_metrics`
    /// so each GET surfaces where its time actually goes — separating
    /// metadata-lookup latency, chunk-store fetch (local + cluster
    /// fabric) latency, and per-chunk decrypt cost. Buckets cover
    /// 100 µs — 5 s, the range observed across local/distributed runs.
    pub gateway_get_phase_duration: HistogramVec,
    /// PUT-path phase latency histogram. Labels:
    /// `phase` ∈ {`encrypt`, `chunk_write`, `composition_record`}.
    /// `composition_record` covers the `CompositionStore::create` +
    /// `bind_name` + Raft-replicated delta emission round trip.
    pub gateway_put_phase_duration: HistogramVec,
    /// `x-kiseki-workflow-ref` header validation outcome counter.
    /// Labels: `result` ∈ {`absent`, `valid`, `invalid`}. Wired in
    /// `runtime.rs` to scrape from
    /// `InMemoryGateway::workflow_ref_writes_total()` on each
    /// metrics gather; ADR-021 / I-WA1 makes the header advisory so
    /// `invalid` writes still succeed — operators use this counter
    /// to spot misconfigured clients.
    pub gateway_workflow_ref_writes_total: IntCounterVec,
    /// ADR-008 rev 2 / ADR-042 §4 — stale-leader redirects emitted on
    /// the protocol boundary. Labels: `protocol` ∈ {`s3`, `native`}.
    /// Incremented every time the gateway returns a leader hint
    /// (307 for S3, NotLeader/ForwardToLeader for native) because
    /// the caller's request arrived at a non-leader. Alarm at
    /// sustained > 20 % of total writes for any tenant.
    pub stale_leader_redirects_total: IntCounterVec,

    /// Phase 18g — native streams refused at the per-tenant cap (I-NG11).
    pub native_stream_cap_rejected_total: prometheus::IntCounter,
    /// Native requests whose token does not hold (ADR-059 D3).
    pub native_tokens_refused_total: prometheus::IntCounter,
    /// See [`crate::sealed_link`].
    pub sealed_link: kiseki_gateway::native::sealed_link::Counters,
    /// Operations of tenants in backpressure mode that were refused because the audit log
    /// could not have a record of them (I-NG7).
    pub audit_operations_refused_total: prometheus::IntCounter,
    /// See [`crate::small_reclaim`].
    pub small_objects_freed_total: prometheus::IntCounter,
    /// See [`crate::orphan_chunks`].
    pub orphan_chunks_freed_total: prometheus::IntCounter,
    /// See [`crate::reseal`].
    pub chunks_sealed_again_total: prometheus::IntCounter,
    /// The same.
    pub chunks_under_retiring_keys: IntGauge,
    /// ADR-003 Rev 3: small objects that this node sealed again.
    pub small_objects_sealed_again_total: prometheus::IntCounter,
    /// ADR-003 Rev 3: small objects here that are still under a key that is being retired.
    pub small_objects_under_retiring_keys: IntGauge,
    /// ADR-003 Rev 3: shards whose log here still has something under such a key.
    pub logs_with_retiring_keys: IntGauge,
    /// See [`kiseki_gateway::mem_gateway::ReplacedSweep`].
    pub replaced_objects_waiting: IntGauge,
    /// The same.
    pub replaced_objects_removed_total: prometheus::IntCounter,
    /// When the audit log last took records of operations from this node.
    pub audit_records_taken_timestamp: IntGauge,
    /// What records of operations take of the device of this node of which they take most, in
    /// thousandths. From 90 on nobody in the cluster gets a record (I-A8).
    pub audit_records_device_permille: IntGauge,
    /// 1 if no operation on this node leaves a record because there is no room (I-A8).
    pub audit_records_no_room: IntGauge,
    /// Since when something waits for the receiver of a tenant's records (`I-A8`).
    pub audit_pipeline_oldest_timestamp: IntGauge,
    /// So many tenants get no record on this node, if it is not all of them (I-A8).
    pub audit_records_tenants_without_room: IntGauge,
    /// When the audit group last agreed what time it is (`I-A8`).
    pub audit_events_marked_timestamp: IntGauge,
    /// Since when the oldest event of the audit group is past its time (`I-A8`).
    pub audit_events_overdue_timestamp: IntGauge,
    /// What waits on this node's own disk (I-A8).
    pub audit_spool_bytes: IntGauge,
    /// How much may (I-A8).
    pub audit_spool_max_bytes: IntGauge,
    /// Since when the signing keys of a tenant's identity providers were not fetched, in
    /// seconds, on the node that fetches them (`F-Acc1`).
    pub identity_provider_keys_age: IntGaugeVec,
    /// Fetches of these keys that failed, on the node that fetches them (`F-Acc1`).
    pub identity_provider_fetch_failures: prometheus::IntCounter,
    /// I-NG19 / ADR-042 §12 — native writes accepted without `workflow_ref`.
    pub native_writes_unattributed_total: IntCounterVec,
    /// `I-NG23`: a renewed lease has no record of its own.
    pub native_lease_renewals_total: IntCounterVec,

    // --- Pool ---
    /// Pool capacity bytes (total).
    pub pool_capacity_total: IntGaugeVec,
    /// Pool capacity bytes (used).
    pub pool_capacity_used: IntGaugeVec,
    /// Per-device pool capacity gauge with labels
    /// `{pool, device_id, kind}` where `kind` is one of
    /// `total` / `used` / `free` (2026-05-15 follow-ups doc D2).
    pub pool_device_capacity_bytes: IntGaugeVec,
    /// Per-device IO error counter with labels `{device_id, op}`
    /// where `op` is one of `read` / `write`. Cheap signal that
    /// surfaces media trouble before a full health probe runs.
    pub pool_device_errors_total: IntCounterVec,

    // --- Node storage (GH #115 chunk-store capacity + dedup) ---
    // Node-level, unlabeled so the cluster aggregator can sum them
    // directly. Refreshed periodically from
    // `AsyncChunkOps::storage_stats()`.
    /// Physical bytes used on this node's chunk-store device pool.
    pub storage_device_used_bytes: IntGauge,
    /// Total physical capacity of this node's chunk-store device pool.
    pub storage_device_total_bytes: IntGauge,
    /// Logical bytes addressed by clients (`sum(refcount × payload)`).
    pub storage_logical_bytes: IntGauge,
    /// Unique stored payload bytes (each content-addressed chunk once).
    pub storage_physical_bytes: IntGauge,
    /// Unique chunk count held locally.
    pub storage_chunk_count: IntGauge,
    /// The system master key epoch new data is sealed under; 0 while
    /// the node holds no key (GH #109, #358).
    pub master_key_epoch: IntGauge,
    /// How many master key epochs the node holds (current + retained).
    pub master_key_epochs_held: IntGauge,
    /// Background audit records this node accepted and has not yet
    /// committed (D29a 2d-3b/c). It grows while the audit group is
    /// unreachable or refuses this node, and under a flood (D40).
    pub audit_background_pending: IntGauge,
    /// Metadata tier on-disk bytes (`KISEKI_DATA_DIR/metadata` —
    /// compositions/views; ADR-030 "meta" tier on the system disk).
    pub storage_meta_bytes: IntGauge,
    /// Small-object tier on-disk bytes (`KISEKI_DATA_DIR/small` —
    /// ADR-030 inline content tier).
    pub storage_small_bytes: IntGauge,
    /// ADR-030 amendment §"admin-driven metadata device role" — this
    /// node's metadata-role device capacity. `kind` is one of `total`
    /// / `used` / `soft_limit` / `hard_limit` / `small_file_budget`.
    /// The cluster aggregator sums `kind=soft_limit` across all nodes
    /// to derive `cluster_max_files` (see `docs/performance/capacity-planning.md`).
    pub node_metadata_capacity_bytes: IntGaugeVec,
    /// Of the shards that this node leads, how many have their inline threshold for which
    /// reason (`I-SF2`, `I-SF7`).
    pub shard_inline_threshold_reason: IntGaugeVec,
    /// Splits that begin by themselves (`I-L6`).
    pub(crate) splits_by_itself: crate::by_itself::Gauges,
    pub(crate) votes: crate::by_itself::mover::Gauges,
    /// Merged shards that are closed (ADR-034 §2b).
    pub(crate) closing: crate::closing::Gauges,
    pub(crate) own_keys: crate::own_keys::Gauges,
    /// Media type of this node's metadata-role device. Info-gauge:
    /// emits `1` for the detected `kind` label only (one of `nvme` /
    /// `ssd` / `hdd` / `unknown`), zero for the others. Pairs with
    /// `node_metadata_capacity_bytes` so the admin UI can show the
    /// media class on the capacity row.
    pub node_metadata_media_type: IntGaugeVec,
    /// 1 for each store of metadata or small files that is on the disk of the system.
    pub node_shared_disk: IntGaugeVec,
    /// ADR-048 §"Backpressure" + I-SE6 — per-pool slab-EC compactor
    /// backlog age (seconds). Reflects the oldest pending-migration
    /// chunk's queue residency. Operators watch this for sustained
    /// growth; values > 60 s correlate with `async_ack_eligible =
    /// false` on the gateway path.
    pub compactor_backlog_seconds: IntGaugeVec,
    /// Chunk-pool capacity split by cost/performance tier (ADR-024):
    /// `{used, total}` for fast (`NVMe`), bulk (`SSD`), cold (`HDD`). The
    /// cluster aggregator sums these so `kiseki-admin capacity` can show
    /// per-class capacity across the heterogeneous fleet.
    pub storage_tier_fast_used: IntGauge,
    /// Fast-tier (`NVMe`) total capacity, this node.
    pub storage_tier_fast_total: IntGauge,
    /// Bulk-tier (`SSD`) used bytes, this node.
    pub storage_tier_bulk_used: IntGauge,
    /// Bulk-tier (`SSD`) total capacity, this node.
    pub storage_tier_bulk_total: IntGauge,
    /// Cold-tier (`HDD`) used bytes, this node.
    pub storage_tier_cold_used: IntGauge,
    /// Cold-tier (`HDD`) total capacity, this node.
    pub storage_tier_cold_total: IntGauge,

    // --- Transport ---
    /// Active transport connections.
    pub transport_connections_active: IntGauge,
    /// Idle transport connections.
    pub transport_connections_idle: IntGauge,

    // --- Shard ---
    /// Delta count per shard.
    pub shard_delta_count: IntGaugeVec,

    // --- Key management ---
    /// Key rotation count.
    pub key_rotation_total: IntCounter,
    /// Crypto-shred count.
    pub crypto_shred_total: IntCounter,

    // --- Cluster fabric (Phase 16a) ---
    /// Cross-node chunk fabric metrics. Wired into
    /// `ClusteredChunkStore` and `GrpcFabricPeer` via
    /// `with_metrics(...)` at runtime construction.
    pub fabric: std::sync::Arc<kiseki_chunk_cluster::FabricMetrics>,

    // --- Multiplexed Raft RPC transport (ADR-041) ---
    /// 8 metrics covering per-shard RPC count + duration + outcomes,
    /// registry size, listener restarts, dispatcher panics, per-peer
    /// connection cap, active connections. Wired into the per-node
    /// `RaftRpcListener` via `with_metrics(...)`.
    pub raft_transport: std::sync::Arc<kiseki_raft::transport_metrics::RaftTransportMetrics>,

    // --- Raft-log durability barrier (#151 W6) ---
    /// 3 metrics covering entries-per-barrier, barrier duration and
    /// barrier count by outcome. Wired into every per-shard
    /// `FjallLogStore` via `PersistentShardStore::open_eventual_with_metrics`
    /// when `KISEKI_RAFT_FLUSH_INTERVAL_MS` is set — i.e. whenever a
    /// periodic barrier exists to measure. Filed as the first ask of
    /// `specs/escalations/2026-12-14-raft-flush-interval-is-an-unmeasured-fixed-tax.md`,
    /// which measured a 3.7× throughput swing on that knob and could
    /// not attribute it because the barrier had no metrics at all.
    pub raft_log: std::sync::Arc<kiseki_raft::log_metrics::RaftLogMetrics>,

    // --- Control-plane Raft (ADR-033 §4) ---
    /// 6 metrics covering control-plane submit count + duration,
    /// apply count, apply-hook duration, namespace gauge, and
    /// leader-forwarded admin RPCs. Wired into
    /// `OpenRaftControlStore` and the storage-admin forwarding
    /// path at runtime construction.
    pub cluster_control: std::sync::Arc<crate::cluster_control::ClusterControlMetrics>,

    // --- Log context (ADR-032) ---
    /// 9 metrics: per-shard append/read/compaction count + duration
    /// histograms, watermark advance count, truncate boundary
    /// gauge, total deltas removed by compaction. Wired into
    /// `RaftShardStore` / `MemShardStore` / `PersistentShardStore`
    /// via `with_metrics(...)` at runtime construction.
    pub log: std::sync::Arc<kiseki_log::LogMetrics>,

    // --- Key manager (security-critical) ---
    /// 5 metrics: rotation count, current epoch gauge, epoch count
    /// gauge, fetch duration histogram, migration-complete count.
    /// Wired into the production key store via
    /// `InstrumentedKeyManager` at runtime construction.
    pub keymanager: std::sync::Arc<kiseki_keymanager::KeyManagerMetrics>,

    // --- Control plane (ADR-027 + ADR-033) ---
    /// 5 metrics: tenant ops + namespace creates + active gauge,
    /// ratio-floor evaluations, alias counter. Owned by the
    /// control crate; consumers (`storage_admin` handlers, ratio
    /// floor evaluator) record directly.
    pub control: std::sync::Arc<kiseki_control::metrics::ControlMetrics>,

    // --- View context (NFS materialization) ---
    /// 5 metrics: versions added/deleted, objects + total versions
    /// gauges, per-shard delta poll counter. Owned by the view
    /// crate; the runtime hands the `Arc` to the `StreamProcessor`
    /// poll loop and the version-store mutators.
    pub view: std::sync::Arc<kiseki_view::metrics::ViewMetrics>,

    // --- Block storage backend ---
    /// 6 metrics: per-device read/write IOP count + byte count +
    /// latency histograms. Wired into `DeviceBackend` impls (when
    /// they record on each `read`/`write` call) — concrete-store
    /// instrumentation lands incrementally.
    pub block: std::sync::Arc<kiseki_block::BlockMetrics>,

    // --- Gateway retry budget (ADR-040 §D7 + §D10 — F-4 closure) ---
    /// Read-path retry counters. Wired into `InMemoryGateway` via
    /// `with_retry_metrics(...)` at runtime construction.
    pub gateway_retry: std::sync::Arc<kiseki_gateway::metrics::GatewayRetryMetrics>,

    // --- Composition persistent store + hydrator (ADR-040 §D10) ---
    /// Metrics covering store on-disk size, hydrator apply duration,
    /// last-applied-seq per shard, skip counter, halt flag, decode
    /// and commit error counters. Cloned into the active
    /// `CompositionStorage` backend (`with_metrics()`) and into
    /// `CompositionHydrator::with_metrics()` at runtime construction.
    pub composition: std::sync::Arc<kiseki_composition::metrics::CompositionMetrics>,

    // --- Storage admin gRPC (ADR-025) ---
    /// `StorageAdminService` per-RPC call counter. Labels:
    /// `rpc` (RPC method name, e.g. `ListPools`) and `outcome`
    /// (`ok`, `client_error`, `server_error`, `unimplemented`).
    /// Cloned into `StorageAdminGrpc::with_metrics()` at runtime
    /// construction.
    pub storage_admin_calls_total: IntCounterVec,
}

impl KisekiMetrics {
    /// Create and register all metrics.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn new() -> Self {
        let registry = Registry::new();

        let raft_commit_latency = HistogramVec::new(
            HistogramOpts::new("kiseki_raft_commit_latency_seconds", "Raft commit latency")
                .buckets(vec![
                    0.0001, 0.0005, 0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0,
                ]),
            &["shard"],
        )
        .expect("metric");
        registry
            .register(Box::new(raft_commit_latency.clone()))
            .expect("register");

        let raft_entries_total =
            IntCounter::new("kiseki_raft_entries_total", "Total Raft entries applied")
                .expect("metric");
        registry
            .register(Box::new(raft_entries_total.clone()))
            .expect("register");

        let chunk_write_bytes =
            IntCounter::new("kiseki_chunk_write_bytes_total", "Chunk bytes written")
                .expect("metric");
        registry
            .register(Box::new(chunk_write_bytes.clone()))
            .expect("register");

        let chunk_read_bytes =
            IntCounter::new("kiseki_chunk_read_bytes_total", "Chunk bytes read").expect("metric");
        registry
            .register(Box::new(chunk_read_bytes.clone()))
            .expect("register");

        let chunk_ec_encode_latency = HistogramVec::new(
            HistogramOpts::new("kiseki_chunk_ec_encode_seconds", "EC encode latency")
                .buckets(vec![0.0001, 0.0005, 0.001, 0.005, 0.01, 0.05]),
            &["strategy"],
        )
        .expect("metric");
        registry
            .register(Box::new(chunk_ec_encode_latency.clone()))
            .expect("register");

        let chunk_persistent_write_phase_duration = HistogramVec::new(
            HistogramOpts::new(
                "kiseki_chunk_persistent_write_phase_duration_seconds",
                "PersistentChunkStore write_chunk phase latency: dedup_check, extent_io, save_meta, device_sync",
            )
            .buckets(vec![
                0.0001, 0.0005, 0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
            ]),
            &["phase"],
        )
        .expect("metric");
        registry
            .register(Box::new(chunk_persistent_write_phase_duration.clone()))
            .expect("register");

        let gateway_requests_total = IntCounterVec::new(
            Opts::new("kiseki_gateway_requests_total", "Gateway request count"),
            &["method", "status"],
        )
        .expect("metric");
        registry
            .register(Box::new(gateway_requests_total.clone()))
            .expect("register");

        let gateway_request_duration = HistogramVec::new(
            HistogramOpts::new(
                "kiseki_gateway_request_duration_seconds",
                "Gateway request duration",
            )
            .buckets(vec![0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0]),
            &["method"],
        )
        .expect("metric");
        registry
            .register(Box::new(gateway_request_duration.clone()))
            .expect("register");

        let gateway_get_phase_duration = HistogramVec::new(
            HistogramOpts::new(
                "kiseki_gateway_get_phase_duration_seconds",
                "Gateway GET phase latency: composition_lookup, chunk_fetch, decrypt",
            )
            .buckets(vec![
                0.0001, 0.0005, 0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
            ]),
            &["phase"],
        )
        .expect("metric");
        registry
            .register(Box::new(gateway_get_phase_duration.clone()))
            .expect("register");

        let gateway_put_phase_duration = HistogramVec::new(
            HistogramOpts::new(
                "kiseki_gateway_put_phase_duration_seconds",
                "Gateway PUT phase latency: encrypt, chunk_write, composition_record",
            )
            .buckets(vec![
                0.0001, 0.0005, 0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
            ]),
            &["phase"],
        )
        .expect("metric");
        registry
            .register(Box::new(gateway_put_phase_duration.clone()))
            .expect("register");

        let gateway_workflow_ref_writes_total = IntCounterVec::new(
            Opts::new(
                "kiseki_gateway_workflow_ref_writes_total",
                "S3 PUTs by x-kiseki-workflow-ref validation outcome (ADR-021 / I-WA1)",
            ),
            &["result"],
        )
        .expect("metric");
        registry
            .register(Box::new(gateway_workflow_ref_writes_total.clone()))
            .expect("register");

        let stale_leader_redirects_total = IntCounterVec::new(
            Opts::new(
                "kiseki_native_topology_stale_leader_redirects_total",
                "ADR-008 rev 2 / ADR-014 — stale-leader redirects emitted on the protocol boundary",
            ),
            // Labels match the call site in `kiseki-gateway::s3_server::
            // leader_unavailable_response` (line 299) which passes
            // `&["s3", "<tenant>"]`. Arity-mismatch with the call site
            // would panic at runtime on every 307 emission. ADR-008
            // rev 2 §"Observability" specifies (protocol, tenant).
            &["protocol", "tenant"],
        )
        .expect("metric");
        registry
            .register(Box::new(stale_leader_redirects_total.clone()))
            .expect("register");

        let sealed_link = crate::sealed_link::counters(&registry);
        let native_tokens_refused_total = prometheus::IntCounter::new(
            "kiseki_native_tokens_refused_total",
            "Requests on the native API whose identity token does not hold (ADR-059)",
        )
        .expect("metric");
        registry
            .register(Box::new(native_tokens_refused_total.clone()))
            .expect("register");
        let orphan_chunks_freed_total = prometheus::IntCounter::new(
            "kiseki_orphan_chunks_freed_total",
            "Chunks that this node freed because no object ever had them (F-D7)",
        )
        .expect("metric");
        registry
            .register(Box::new(orphan_chunks_freed_total.clone()))
            .expect("register");
        let chunks_sealed_again_total = prometheus::IntCounter::new(
            "kiseki_chunks_sealed_again_total",
            "Chunks that this node sealed again under a later system key, with nothing left under a key that is being retired",
        )
        .expect("metric");
        registry
            .register(Box::new(chunks_sealed_again_total.clone()))
            .expect("register");
        let chunks_under_retiring_keys = IntGauge::new(
            "kiseki_chunks_under_retiring_keys",
            "Chunks of the shards that this node leads that the last round found under a system key that is being retired, and left there",
        )
        .expect("metric");
        registry
            .register(Box::new(chunks_under_retiring_keys.clone()))
            .expect("register");
        let small_objects_sealed_again_total = prometheus::IntCounter::new(
            "kiseki_small_objects_sealed_again_total",
            "Small objects that this node sealed again under a later system key",
        )
        .expect("metric");
        registry
            .register(Box::new(small_objects_sealed_again_total.clone()))
            .expect("register");
        let small_objects_under_retiring_keys = IntGauge::new(
            "kiseki_small_objects_under_retiring_keys",
            "Small objects on this node that the last pass left under a system key that is being retired; 1 while it is not known",
        )
        .expect("metric");
        registry
            .register(Box::new(small_objects_under_retiring_keys.clone()))
            .expect("register");
        let logs_with_retiring_keys = IntGauge::new(
            "kiseki_logs_with_retiring_keys",
            "Shards whose log on this node still has something under a system key that is being retired, or cannot be asked",
        )
        .expect("metric");
        registry
            .register(Box::new(logs_with_retiring_keys.clone()))
            .expect("register");
        let small_objects_freed_total = prometheus::IntCounter::new(
            "kiseki_small_objects_freed_total",
            "Contents of small objects that this node freed because no object has them any more (I-SF6)",
        )
        .expect("metric");
        registry
            .register(Box::new(small_objects_freed_total.clone()))
            .expect("register");
        let replaced_objects_waiting = IntGauge::new(
            "kiseki_replaced_objects_waiting",
            "Replaced objects whose rows are still there, in the shards that this node leads (I-C2)",
        )
        .expect("metric");
        registry
            .register(Box::new(replaced_objects_waiting.clone()))
            .expect("register");
        let replaced_objects_removed_total = prometheus::IntCounter::new(
            "kiseki_replaced_objects_removed_total",
            "Replaced objects whose rows this node has removed (I-C2)",
        )
        .expect("metric");
        registry
            .register(Box::new(replaced_objects_removed_total.clone()))
            .expect("register");
        let audit_operations_refused_total = prometheus::IntCounter::new(
            "kiseki_audit_operations_refused_total",
            "Operations refused because the audit log could not have a record of them (I-NG7)",
        )
        .expect("metric");
        registry
            .register(Box::new(audit_operations_refused_total.clone()))
            .expect("register");
        let audit_records_taken_timestamp = IntGauge::new(
            "kiseki_audit_records_taken_timestamp_seconds",
            "When the audit log last took records of operations from this node (Unix time)",
        )
        .expect("metric");
        registry
            .register(Box::new(audit_records_taken_timestamp.clone()))
            .expect("register");
        let audit_records_device_permille = IntGauge::new(
            "kiseki_audit_records_device_permille",
            "What records of operations take of the fullest data device, in thousandths; the audit \
             log of the cluster stops at 90",
        )
        .expect("metric");
        registry
            .register(Box::new(audit_records_device_permille.clone()))
            .expect("register");
        let audit_records_no_room = IntGauge::new(
            "kiseki_audit_records_no_room",
            "1 if no operation on this node leaves an audit record, because the disks have as \
             much of them as they may",
        )
        .expect("metric");
        registry
            .register(Box::new(audit_records_no_room.clone()))
            .expect("register");
        let audit_records_tenants_without_room = IntGauge::new(
            "kiseki_audit_records_tenants_without_room",
            "So many tenants leave no audit records on this node, because what is kept of theirs takes as much as it may",
        )
        .expect("metric");
        registry
            .register(Box::new(audit_records_tenants_without_room.clone()))
            .expect("register");
        let audit_pipeline_oldest_timestamp = IntGauge::new(
            "kiseki_audit_pipeline_oldest_timestamp_seconds",
            "When the oldest record of operations ended that a tenant's receiver has not confirmed \
             (Unix time); 0 if nothing waits, and at every node but the leader of the audit log",
        )
        .expect("metric");
        registry
            .register(Box::new(audit_pipeline_oldest_timestamp.clone()))
            .expect("register");
        let audit_events_marked_timestamp = IntGauge::new(
            "kiseki_audit_events_marked_timestamp_seconds",
            "When the audit log last set the time that its own events are as old as by (Unix \
             time); about once a day. 0 at every node but the leader of the audit log",
        )
        .expect("metric");
        registry
            .register(Box::new(audit_events_marked_timestamp.clone()))
            .expect("register");
        let audit_events_overdue_timestamp = IntGauge::new(
            "kiseki_audit_events_overdue_timestamp_seconds",
            "Since when the oldest event is past its time that the audit log keeps all the same, \
             for a hold or a pipeline (Unix time); 0 if there is none, and at every node but the \
             leader of the audit log",
        )
        .expect("metric");
        registry
            .register(Box::new(audit_events_overdue_timestamp.clone()))
            .expect("register");
        let audit_spool_bytes = IntGauge::new(
            "kiseki_audit_spool_bytes",
            "Records of operations that wait on the system disk of this node, in bytes",
        )
        .expect("metric");
        registry
            .register(Box::new(audit_spool_bytes.clone()))
            .expect("register");
        let audit_spool_max_bytes = IntGauge::new(
            "kiseki_audit_spool_max_bytes",
            "How much of the system disk such records may take now, in bytes",
        )
        .expect("metric");
        registry
            .register(Box::new(audit_spool_max_bytes.clone()))
            .expect("register");
        let identity_provider_keys_age = IntGaugeVec::new(
            Opts::new(
                "kiseki_identity_provider_keys_age_seconds",
                "Since the signing keys of the tenant's identity providers were last fetched (ADR-059)",
            ),
            &["tenant"],
        )
        .expect("metric");
        registry
            .register(Box::new(identity_provider_keys_age.clone()))
            .expect("register");
        let identity_provider_fetch_failures = prometheus::IntCounter::new(
            "kiseki_identity_provider_fetch_failures_total",
            "Fetches of the signing keys of a tenant's identity providers that failed (ADR-059)",
        )
        .expect("metric");
        registry
            .register(Box::new(identity_provider_fetch_failures.clone()))
            .expect("register");
        let native_stream_cap_rejected_total = prometheus::IntCounter::new(
            "kiseki_native_stream_cap_rejected_total",
            "I-NG11 — native streaming writes refused at the per-tenant concurrent-stream cap",
        )
        .expect("metric");
        registry
            .register(Box::new(native_stream_cap_rejected_total.clone()))
            .expect("register");

        let native_writes_unattributed_total = IntCounterVec::new(
            Opts::new(
                "kiseki_native_writes_unattributed_total",
                "I-NG19 / ADR-042 §12 — native writes accepted without workflow_ref under the default policy",
            ),
            &["tenant"],
        )
        .expect("metric");
        registry
            .register(Box::new(native_writes_unattributed_total.clone()))
            .expect("register");

        let native_lease_renewals_total = IntCounterVec::new(
            Opts::new(
                "kiseki_native_lease_renewals_total",
                "I-NG23 - leases on files that their holders renewed",
            ),
            &["tenant", "namespace"],
        )
        .expect("metric");
        registry
            .register(Box::new(native_lease_renewals_total.clone()))
            .expect("register");

        let pool_capacity_total = IntGaugeVec::new(
            Opts::new("kiseki_pool_capacity_total_bytes", "Pool total capacity"),
            &["pool"],
        )
        .expect("metric");
        registry
            .register(Box::new(pool_capacity_total.clone()))
            .expect("register");

        let pool_capacity_used = IntGaugeVec::new(
            Opts::new("kiseki_pool_capacity_used_bytes", "Pool used capacity"),
            &["pool"],
        )
        .expect("metric");
        registry
            .register(Box::new(pool_capacity_used.clone()))
            .expect("register");

        // Per-device pool capacity (D2). `kind` is `total` / `used` /
        // `free`. Wired from FileBackedDevice / DeviceBackend stats —
        // the runtime fills the gauges from the StorageAdminService
        // payloads (`ListDevicesResponse`) on its periodic refresh.
        let pool_device_capacity_bytes = IntGaugeVec::new(
            Opts::new(
                "kiseki_pool_device_capacity_bytes",
                "Per-device capacity (kind = total | used | free)",
            ),
            &["pool", "device_id", "kind"],
        )
        .expect("metric");
        registry
            .register(Box::new(pool_device_capacity_bytes.clone()))
            .expect("register");

        let pool_device_errors_total = IntCounterVec::new(
            Opts::new(
                "kiseki_pool_device_errors_total",
                "Per-device IO error counter (op = read | write)",
            ),
            &["device_id", "op"],
        )
        .expect("metric");
        registry
            .register(Box::new(pool_device_errors_total.clone()))
            .expect("register");

        // Node storage capacity + dedup (GH #115).
        let storage_device_used_bytes = IntGauge::new(
            "kiseki_storage_device_used_bytes",
            "Chunk-store device pool bytes used (this node)",
        )
        .expect("metric");
        registry
            .register(Box::new(storage_device_used_bytes.clone()))
            .expect("register");

        let storage_device_total_bytes = IntGauge::new(
            "kiseki_storage_device_total_bytes",
            "Chunk-store device pool total capacity (this node)",
        )
        .expect("metric");
        registry
            .register(Box::new(storage_device_total_bytes.clone()))
            .expect("register");

        let storage_logical_bytes = IntGauge::new(
            "kiseki_storage_logical_bytes",
            "Logical bytes addressed by clients (sum refcount × payload)",
        )
        .expect("metric");
        registry
            .register(Box::new(storage_logical_bytes.clone()))
            .expect("register");

        let storage_physical_bytes = IntGauge::new(
            "kiseki_storage_physical_bytes",
            "Unique stored payload bytes (each chunk once)",
        )
        .expect("metric");
        registry
            .register(Box::new(storage_physical_bytes.clone()))
            .expect("register");

        let storage_chunk_count = IntGauge::new(
            "kiseki_storage_chunk_count",
            "Unique chunk count held locally",
        )
        .expect("metric");
        registry
            .register(Box::new(storage_chunk_count.clone()))
            .expect("register");

        let master_key_epoch = IntGauge::new(
            "kiseki_master_key_epoch",
            "System master key epoch new data is sealed under (0 = no key)",
        )
        .expect("metric");
        registry
            .register(Box::new(master_key_epoch.clone()))
            .expect("register");
        let master_key_epochs_held = IntGauge::new(
            "kiseki_master_key_epochs_held",
            "System master key epochs this node holds (current + retained)",
        )
        .expect("metric");
        registry
            .register(Box::new(master_key_epochs_held.clone()))
            .expect("register");

        let audit_background_pending = IntGauge::new(
            "kiseki_audit_background_pending",
            "Background audit records accepted and not yet committed",
        )
        .expect("metric");
        registry
            .register(Box::new(audit_background_pending.clone()))
            .expect("register");

        let storage_meta_bytes = IntGauge::new(
            "kiseki_storage_meta_bytes",
            "Metadata tier on-disk bytes (system disk, ADR-030 last-resort tier)",
        )
        .expect("metric");
        registry
            .register(Box::new(storage_meta_bytes.clone()))
            .expect("register");

        let storage_small_bytes = IntGauge::new(
            "kiseki_storage_small_bytes",
            "Small-object inline tier on-disk bytes (system disk, ADR-030)",
        )
        .expect("metric");
        registry
            .register(Box::new(storage_small_bytes.clone()))
            .expect("register");

        // ADR-030 amendment §"admin-driven metadata device role" —
        // per-node metadata capacity gauge. `kind` labels:
        //   total            — raw device capacity (bytes)
        //   used             — bytes currently in use
        //   soft_limit       — meta_soft_limit_pct of total
        //   hard_limit       — meta_hard_limit_pct of total
        //   small_file_budget — soft_limit - used (room for inline)
        // The cluster aggregator sums `kind=soft_limit` across all
        // nodes to derive `cluster_max_files`.
        let node_metadata_capacity_bytes = IntGaugeVec::new(
            Opts::new(
                "kiseki_node_metadata_capacity_bytes",
                "Per-node metadata-role device capacity (kind = total | used | soft_limit | hard_limit | small_file_budget)",
            ),
            &["kind"],
        )
        .expect("metric");
        registry
            .register(Box::new(node_metadata_capacity_bytes.clone()))
            .expect("register");
        let shard_inline_threshold_reason = IntGaugeVec::new(
            Opts::new(
                "kiseki_shard_inline_threshold_reason",
                "Shards that this node leads, by why their inline threshold is what it is (reason = normal | soft_limit | hard_limit | floor | log_rate)",
            ),
            &["reason"],
        )
        .expect("metric");
        registry
            .register(Box::new(shard_inline_threshold_reason.clone()))
            .expect("register");
        let splits_by_itself = crate::by_itself::Gauges::register(&registry).expect("register");
        let votes = crate::by_itself::mover::Gauges::register(&registry).expect("register");
        let closing = crate::closing::Gauges::register(&registry).expect("register");
        let own_keys = crate::own_keys::Gauges::register(&registry).expect("register");

        // Info-gauge: emits 1 for the detected media class, 0 for the
        // others. Lets the admin UI render the media-class tag next to
        // the capacity row without a separate API call.
        let node_metadata_media_type = IntGaugeVec::new(
            Opts::new(
                "kiseki_node_metadata_media_type",
                "Media type of this node's metadata-role device (one-hot)",
            ),
            &["kind"],
        )
        .expect("metric");
        registry
            .register(Box::new(node_metadata_media_type.clone()))
            .expect("register");

        let node_shared_disk = IntGaugeVec::new(
            Opts::new(
                crate::shared_disk::METRIC,
                "Metadata or small files on the disk of the system (1), by store",
            ),
            &["store"],
        )
        .expect("metric");
        registry
            .register(Box::new(node_shared_disk.clone()))
            .expect("register");

        // ADR-048 §"Backpressure" — per-pool compactor backlog age.
        let compactor_backlog_seconds = IntGaugeVec::new(
            Opts::new(
                "kiseki_compactor_backlog_seconds",
                "Slab-EC compactor backlog age (seconds), per pool",
            ),
            &["pool"],
        )
        .expect("metric");
        registry
            .register(Box::new(compactor_backlog_seconds.clone()))
            .expect("register");

        let mk_tier = |name: &str, help: &str, reg: &Registry| -> IntGauge {
            let g = IntGauge::new(name, help).expect("metric");
            reg.register(Box::new(g.clone())).expect("register");
            g
        };
        let storage_tier_fast_used = mk_tier(
            "kiseki_storage_tier_fast_used_bytes",
            "Fast-tier (NVMe) used",
            &registry,
        );
        let storage_tier_fast_total = mk_tier(
            "kiseki_storage_tier_fast_total_bytes",
            "Fast-tier (NVMe) total",
            &registry,
        );
        let storage_tier_bulk_used = mk_tier(
            "kiseki_storage_tier_bulk_used_bytes",
            "Bulk-tier (SSD) used",
            &registry,
        );
        let storage_tier_bulk_total = mk_tier(
            "kiseki_storage_tier_bulk_total_bytes",
            "Bulk-tier (SSD) total",
            &registry,
        );
        let storage_tier_cold_used = mk_tier(
            "kiseki_storage_tier_cold_used_bytes",
            "Cold-tier (HDD) used",
            &registry,
        );
        let storage_tier_cold_total = mk_tier(
            "kiseki_storage_tier_cold_total_bytes",
            "Cold-tier (HDD) total",
            &registry,
        );

        let transport_connections_active = IntGauge::new(
            "kiseki_transport_connections_active",
            "Active transport connections",
        )
        .expect("metric");
        registry
            .register(Box::new(transport_connections_active.clone()))
            .expect("register");

        let transport_connections_idle = IntGauge::new(
            "kiseki_transport_connections_idle",
            "Idle transport connections",
        )
        .expect("metric");
        registry
            .register(Box::new(transport_connections_idle.clone()))
            .expect("register");

        let shard_delta_count = IntGaugeVec::new(
            Opts::new("kiseki_shard_delta_count", "Delta count per shard"),
            &["shard"],
        )
        .expect("metric");
        registry
            .register(Box::new(shard_delta_count.clone()))
            .expect("register");

        let key_rotation_total =
            IntCounter::new("kiseki_key_rotation_total", "Key rotations performed")
                .expect("metric");
        registry
            .register(Box::new(key_rotation_total.clone()))
            .expect("register");

        let crypto_shred_total = IntCounter::new(
            "kiseki_crypto_shred_total",
            "Crypto-shred operations performed",
        )
        .expect("metric");
        registry
            .register(Box::new(crypto_shred_total.clone()))
            .expect("register");

        let fabric = std::sync::Arc::new(
            kiseki_chunk_cluster::FabricMetrics::register(&registry)
                .expect("fabric metrics register"),
        );

        let raft_transport = std::sync::Arc::new(
            kiseki_raft::transport_metrics::RaftTransportMetrics::register(&registry)
                .expect("raft transport metrics register"),
        );

        let raft_log = std::sync::Arc::new(
            kiseki_raft::log_metrics::RaftLogMetrics::register(&registry)
                .expect("raft log metrics register"),
        );

        let cluster_control = std::sync::Arc::new(
            crate::cluster_control::ClusterControlMetrics::register(&registry)
                .expect("cluster-control metrics register"),
        );

        let log = std::sync::Arc::new(
            kiseki_log::LogMetrics::register(&registry).expect("log metrics register"),
        );
        // W12 (2026-06-02): intent-fan coalescing histograms — batch_size +
        // coalesce_wait. Free functions, no struct returned.
        kiseki_log::intent_metrics::register(&registry).expect("intent_metrics register");

        let keymanager = std::sync::Arc::new(
            kiseki_keymanager::KeyManagerMetrics::register(&registry)
                .expect("keymanager metrics register"),
        );

        let control = std::sync::Arc::new(
            kiseki_control::metrics::ControlMetrics::register(&registry)
                .expect("control metrics register"),
        );

        let view = std::sync::Arc::new(
            kiseki_view::metrics::ViewMetrics::register(&registry).expect("view metrics register"),
        );

        let block = std::sync::Arc::new(
            kiseki_block::BlockMetrics::register(&registry).expect("block metrics register"),
        );

        let gateway_retry = std::sync::Arc::new(
            kiseki_gateway::metrics::GatewayRetryMetrics::register(&registry)
                .expect("gateway retry metrics register"),
        );

        let composition = std::sync::Arc::new(
            kiseki_composition::metrics::CompositionMetrics::register(&registry)
                .expect("composition metrics register"),
        );

        let storage_admin_calls_total = IntCounterVec::new(
            Opts::new(
                "kiseki_storage_admin_calls_total",
                "StorageAdminService gRPC calls (ADR-025) by RPC and outcome",
            ),
            &["rpc", "outcome"],
        )
        .expect("metric");
        registry
            .register(Box::new(storage_admin_calls_total.clone()))
            .expect("register");

        // ADR-047 hot-path timers: register the `kiseki_hotpath_*`
        // histogram-vec when the `hot-path-trace` feature is on. OFF
        // builds skip this entirely — no metric appears on /metrics,
        // no allocation, no atomic. The function is fully cfg-gated
        // inside kiseki-tracing so a non-feature build sees no symbol.
        #[cfg(feature = "hot-path-trace")]
        kiseki_tracing::hot_path::register(&registry).expect("hotpath metric register");

        Self {
            registry,
            raft_commit_latency,
            raft_entries_total,
            chunk_write_bytes,
            chunk_read_bytes,
            chunk_ec_encode_latency,
            chunk_persistent_write_phase_duration,
            gateway_requests_total,
            gateway_request_duration,
            gateway_get_phase_duration,
            gateway_put_phase_duration,
            gateway_workflow_ref_writes_total,
            stale_leader_redirects_total,
            native_stream_cap_rejected_total,
            native_tokens_refused_total,
            sealed_link,
            audit_operations_refused_total,
            small_objects_freed_total,
            orphan_chunks_freed_total,
            chunks_sealed_again_total,
            chunks_under_retiring_keys,
            small_objects_sealed_again_total,
            small_objects_under_retiring_keys,
            logs_with_retiring_keys,
            replaced_objects_waiting,
            replaced_objects_removed_total,
            audit_records_taken_timestamp,
            audit_records_device_permille,
            audit_records_no_room,
            audit_pipeline_oldest_timestamp,
            audit_records_tenants_without_room,
            audit_events_marked_timestamp,
            audit_events_overdue_timestamp,
            audit_spool_bytes,
            audit_spool_max_bytes,
            identity_provider_keys_age,
            identity_provider_fetch_failures,
            native_writes_unattributed_total,
            native_lease_renewals_total,
            pool_capacity_total,
            pool_capacity_used,
            pool_device_capacity_bytes,
            pool_device_errors_total,
            storage_device_used_bytes,
            storage_device_total_bytes,
            storage_logical_bytes,
            storage_physical_bytes,
            storage_chunk_count,
            master_key_epoch,
            master_key_epochs_held,
            audit_background_pending,
            storage_meta_bytes,
            storage_small_bytes,
            node_metadata_capacity_bytes,
            shard_inline_threshold_reason,
            splits_by_itself,
            votes,
            closing,
            own_keys,
            node_metadata_media_type,
            node_shared_disk,
            compactor_backlog_seconds,
            storage_tier_fast_used,
            storage_tier_fast_total,
            storage_tier_bulk_used,
            storage_tier_bulk_total,
            storage_tier_cold_used,
            storage_tier_cold_total,
            transport_connections_active,
            transport_connections_idle,
            shard_delta_count,
            key_rotation_total,
            crypto_shred_total,
            fabric,
            raft_transport,
            raft_log,
            cluster_control,
            log,
            keymanager,
            control,
            view,
            block,
            gateway_retry,
            composition,
            storage_admin_calls_total,
        }
    }

    /// Encode all metrics as Prometheus text format.
    ///
    /// Merges TWO registries into one exposition (GH #230 review
    /// blocker): this struct's custom registry, plus the process-wide
    /// prometheus DEFAULT registry. Crates that register via the
    /// `prometheus::register_*!` macros (kiseki-log's committer
    /// backpressure gauges, dedup/snapshot-cap/watermark-skip counters;
    /// kiseki-gateway's pNFS DS write-buffer metrics) land in the
    /// default registry — without this merge they were unscrapeable.
    /// No dedupe pass: the family names are disjoint by construction
    /// (the custom registry's `kiseki_log_*` names — append, read,
    /// compaction, truncate, `watermark_advance` — do not collide with
    /// the macro-registered ones; verified by name across the
    /// workspace).
    #[must_use]
    pub fn encode(&self) -> String {
        let encoder = TextEncoder::new();
        let mut metric_families = self.registry.gather();
        metric_families.extend(prometheus::default_registry().gather());
        let mut buffer = Vec::new();
        encoder.encode(&metric_families, &mut buffer).unwrap_or(());
        String::from_utf8(buffer).unwrap_or_default()
    }

    /// The room of each data device, and of each tier. `shown` are those of the last time: the
    /// series of one that is gone, or that has been emptied, end (ADR-050 D10).
    pub fn show_devices(&self, devices: &[DeviceUsage], shown: &mut BTreeSet<String>) {
        let bytes = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
        let mut tiers = [(0u64, 0u64); 3];
        let mut now = BTreeSet::new();
        for device in devices.iter().filter(|d| d.total_bytes > 0) {
            let (used, total) = (device.used_bytes, device.total_bytes);
            let id = uuid::Uuid::from_bytes(device.device_id).to_string();
            let free = total.saturating_sub(used);
            for (what, value) in [("total", total), ("used", used), ("free", free)] {
                let series = &self.pool_device_capacity_bytes;
                series
                    .with_label_values(&["data", &id, what])
                    .set(bytes(value));
            }
            now.insert(id);
            let tier = &mut tiers[match StorageTier::of(device.medium) {
                StorageTier::Fast => 0,
                StorageTier::Bulk => 1,
                StorageTier::Cold => 2,
            }];
            tier.0 = tier.0.saturating_add(used);
            tier.1 = tier.1.saturating_add(total);
        }
        for gone in shown.difference(&now) {
            for what in ["total", "used", "free"] {
                let labels = ["data", gone, what];
                let _ = self.pool_device_capacity_bytes.remove_label_values(&labels);
            }
        }
        *shown = now;
        let of_tiers = [
            (&self.storage_tier_fast_used, &self.storage_tier_fast_total),
            (&self.storage_tier_bulk_used, &self.storage_tier_bulk_total),
            (&self.storage_tier_cold_used, &self.storage_tier_cold_total),
        ];
        for ((used, total), of) in of_tiers.into_iter().zip(tiers) {
            used.set(bytes(of.0));
            total.set(bytes(of.1));
        }
    }
}

impl Default for KisekiMetrics {
    fn default() -> Self {
        Self::new()
    }
}

/// Record the `KISEKI_AUDIT_CROSS_TENANT_READ` posture at boot.
///
/// A cluster admin able to read tenant-scoped audit events is a documented
/// security downgrade, so it is recorded like one: an audit event at every
/// boot while it is active, following the ADR-038 §D4.2 precedent used for
/// the plaintext-NFS fallback. Written to the system shard — it is a
/// cluster posture, not any one tenant's event.
///
/// Route (a) (D29d(d), 2026-12-19): the downgrade takes effect only once
/// its record is committed. Until then cross-tenant reads stay refused.
/// The record is retried in the background until it commits: the
/// replicated audit group cannot commit before a majority of nodes is up,
/// so a single attempt at boot would switch the opt-in off for good
/// (2d-3c). Each retry is a new commit, so a timed-out attempt that did
/// apply may leave a second record of the same posture.
fn emit_cross_tenant_audit_posture(
    auth: &crate::web::auth::AuthConfig,
    audit: Option<&crate::web::admin_extra::AuditHandle>,
    node_id: u64,
) {
    use kiseki_audit::event::{AuditEvent, AuditEventType};
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
    use std::sync::atomic::Ordering;
    use std::time::{SystemTime, UNIX_EPOCH};

    if !auth.audit_cross_tenant_read {
        return;
    }
    let Some(store) = audit.cloned() else {
        tracing::warn!(
            target: "kiseki::audit::security",
            "KISEKI_AUDIT_CROSS_TENANT_READ=true with no audit log: cluster admins can read \
        tenant-scoped audit events (I-A3 downgrade)"
        );
        return;
    };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0));
    let event = AuditEvent {
        sequence: kiseki_common::ids::SequenceNumber(0),
        timestamp: DeltaTimestamp {
            hlc: HybridLogicalClock {
                physical_ms: now_ms,
                logical: 0,
                node_id: kiseki_common::ids::NodeId(node_id),
            },
            wall: WallTime {
                millis_since_epoch: now_ms,
                timezone: "UTC".into(),
            },
            quality: ClockQuality::Ntp,
        },
        event_type: AuditEventType::SecurityDowngradeEnabled,
        tenant_id: None,
        actor: "kiseki-server".into(),
        description: "cluster-admin cross-tenant audit reads permitted \
(I-A3 downgrade) — operator opted in via KISEKI_AUDIT_CROSS_TENANT_READ=true"
            .into(),
        origin_node: None,
    };
    let pending = std::sync::Arc::clone(&auth.cross_tenant_posture_pending);
    pending.store(true, Ordering::Release);
    tokio::spawn(async move {
        loop {
            match store.append_committed(event.clone()).await {
                Ok(()) => {
                    pending.store(false, Ordering::Release);
                    tracing::warn!(
                        target: "kiseki::audit::security",
                        "KISEKI_AUDIT_CROSS_TENANT_READ=true: cluster admins can read \
                    tenant-scoped audit events (I-A3 downgrade). Each such read is recorded in \
                    the read tenant's own audit shard."
                    );
                    return;
                }
                Err(e) => {
                    tracing::error!(
                        target: "kiseki::audit::security",
                        error = %e,
                        "KISEKI_AUDIT_CROSS_TENANT_READ=true not yet applied: the downgrade \
                    record is not committed, so cross-tenant audit reads stay refused (I-A3); \
                    retrying"
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
            }
        }
    });
}

/// Start the metrics + admin UI HTTP server on the given address.
///
/// Serves:
/// - `GET /metrics` — Prometheus text exposition format
/// - `GET /health` — `200 OK` (load balancer probe)
/// - `GET /cluster/info` — JSON cluster info with leader discovery
/// - `GET /ui` — Admin dashboard (HTMX + Chart.js)
/// - `GET /ui/api/*` — JSON API endpoints
/// - `GET /ui/fragment/*` — HTMX HTML partial endpoints
/// - `GET /ui/logo` — Logo image
#[allow(clippy::too_many_arguments)] // wire many distinct ops handles into the metrics server boot
pub(crate) async fn run_metrics_server(
    addr: SocketAddr,
    metrics: KisekiMetrics,
    peer_addrs: Vec<String>,
    log_store: Option<std::sync::Arc<dyn kiseki_log::LogOps + Send + Sync>>,
    node_info: crate::web::api::NodeInfo,
    compositions: Option<std::sync::Arc<kiseki_composition::composition::CompositionStore>>,
    local_chunk_store: Option<std::sync::Arc<dyn kiseki_chunk::AsyncChunkOps>>,
    small_objects: Option<std::sync::Arc<kiseki_chunk::SmallObjectStore>>,
    cluster_control: Option<std::sync::Arc<crate::cluster_control::ControlStateMachine>>,
    cluster_control_store: Option<std::sync::Arc<crate::cluster_control::OpenRaftControlStore>>,
    rights: Option<std::sync::Arc<crate::cluster_control::rights::KeptRights>>,
    audit: Option<crate::web::admin_extra::AuditHandle>,
    master_keys: kiseki_gateway::master_keys::MasterKeySlot,
    key_status: std::sync::Arc<crate::reseal::count::KeyStatus>,
    tenants: Option<crate::web::admin_extra::TenantHandle>,
    namespaces: Option<crate::web::admin_extra::NamespaceHandle>,
    access_requests: std::sync::Arc<dyn kiseki_control::iam::AccessRequestRegistry>,
    drain: Option<crate::web::admin_extra::DrainHandle>,
    master_key_ready: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::io::Result<()> {
    use crate::web;

    // Set up the metrics aggregator for cluster-wide view.
    let metrics_addr = addr.to_string();
    let aggregator = std::sync::Arc::new(web::aggregator::MetricsAggregator::new(metrics_addr, 10));

    // Diagnostic store: metric history (3h) + event log (10K events).
    let diagnostics = web::events::new_shared();

    // Clone metrics for the encode closure.
    let metrics_for_ui = metrics.clone();
    // Built before `UiState` so the state can carry it: the D5 audit
    // fan-out needs the admin token to query a peer's `/admin/audit/query`.
    let auth = web::auth::AuthConfig::from_env();

    emit_cross_tenant_audit_posture(&auth, audit.as_ref(), node_info.node_id);

    let ui_state = web::api::UiState {
        aggregator: std::sync::Arc::clone(&aggregator),
        metrics_encode: std::sync::Arc::new(move || metrics_for_ui.encode()),
        diagnostics: std::sync::Arc::clone(&diagnostics),
        log_store,
        node_info,
        compositions,
        local_chunk_store,
        small_objects,
        cluster_control,
        cluster_control_store,
        rights,
        audit,
        master_keys,
        key_status,
        tenants,
        namespaces,
        access_requests: Some(access_requests),
        drain,
        auth: auth.clone(),
    };

    // Auth config snapshot at boot. `/metrics`, `/health`, `/ui/logo`
    // intentionally stay open (probe surface); `/admin/*`, `/ui/*`
    // and `/cluster/info` go through the auth-tier router. See
    // `web::auth` for the env-var contract.
    tracing::info!(
        addr = %addr,
        admin_token_set = auth.admin_token.is_some(),
        client_token_set = auth.client_token.is_some(),
        admin_auth_disabled = auth.admin_auth_disabled,
        cluster_info_public = auth.cluster_info_public,
        audit_cross_tenant_read = auth.audit_cross_tenant_read,
        cross_tenant_posture_pending = !auth.cross_tenant_read_permitted() && auth.audit_cross_tenant_read,
        "metrics + admin UI auth posture",
    );

    // Build combined router: metrics + health + admin UI.
    let app = Router::new()
        .route("/metrics", get(metrics_handler))
        .route(
            "/health",
            get(move || {
                let ready = std::sync::Arc::clone(&master_key_ready);
                async move { health_status(&ready) }
            }),
        )
        .route("/ui/logo", get(logo_handler))
        .with_state(metrics)
        .merge(web::api::ui_router(ui_state, auth));

    tracing::info!(addr = %addr, "metrics + admin UI server listening");

    // Spawn background peer scraper + diagnostic recorder.
    let scrape_agg = std::sync::Arc::clone(&aggregator);
    let scrape_diag = std::sync::Arc::clone(&diagnostics);
    let scrape_peers = peer_addrs;
    tokio::spawn(async move {
        let interval = scrape_agg.interval();
        loop {
            for peer in &scrape_peers {
                scrape_agg.scrape_peer(peer).await;
            }
            // Record cluster snapshot into diagnostic history.
            let summary = scrape_agg.cluster_summary().await;
            {
                let mut diag = scrape_diag.write().await;
                diag.record_snapshot(
                    summary.aggregate,
                    summary.healthy_nodes,
                    summary.total_nodes,
                );
            }
            tokio::time::sleep(interval).await;
        }
    });

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app)
        .await
        .map_err(std::io::Error::other)
}

async fn logo_handler() -> impl axum::response::IntoResponse {
    // Serve the embedded logo image.
    let logo_bytes: &[u8] = include_bytes!("static/logo.png");
    (
        axum::http::StatusCode::OK,
        [("content-type", "image/png")],
        logo_bytes,
    )
}

async fn metrics_handler(
    axum::extract::State(metrics): axum::extract::State<KisekiMetrics>,
) -> String {
    metrics.encode()
}

/// `/health`: 200 only once this node holds the system master key
/// (GH #109). Without it the node refuses all data, so it is not ready.
fn health_status(
    master_key_ready: &std::sync::atomic::AtomicBool,
) -> (axum::http::StatusCode, &'static str) {
    if master_key_ready.load(std::sync::atomic::Ordering::Acquire) {
        (axum::http::StatusCode::OK, "OK")
    } else {
        (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "NOT READY: no system master key from the keyserver yet (GH #109)",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_encode_after_observation() {
        let m = KisekiMetrics::new();
        // Observe some values so they appear in the output.
        m.raft_commit_latency
            .with_label_values(&["test"])
            .observe(0.001);
        m.chunk_write_bytes.inc_by(100);
        m.gateway_requests_total
            .with_label_values(&["GET", "200"])
            .inc();

        let output = m.encode();
        assert!(
            output.contains("kiseki_raft_commit_latency_seconds"),
            "histogram should appear after observation"
        );
        assert!(
            output.contains("kiseki_chunk_write_bytes_total"),
            "counter should appear after increment"
        );
        assert!(
            output.contains("kiseki_gateway_requests_total"),
            "counter vec should appear after increment"
        );
    }

    #[test]
    fn encode_merges_default_registry_families() {
        // GH #230 review blocker: kiseki-log's backpressure metrics
        // (and three pre-existing counters) register via the
        // `prometheus::register_*!` macros into the process-wide
        // DEFAULT registry, not KisekiMetrics' custom one. Fire a
        // counter registered the same way and assert the merged
        // /metrics output carries it alongside a custom-registry
        // family.
        let probe = prometheus::IntCounter::new(
            "kiseki_test_default_registry_probe_total",
            "test probe for the default-registry gather-merge",
        )
        .expect("metric");
        prometheus::default_registry()
            .register(Box::new(probe.clone()))
            .expect("register probe into the default registry");
        probe.inc();

        let m = KisekiMetrics::new();
        m.chunk_write_bytes.inc();
        let output = m.encode();
        assert!(
            output.contains("kiseki_test_default_registry_probe_total"),
            "default-registry family must appear in the merged /metrics output"
        );
        assert!(
            output.contains("kiseki_chunk_write_bytes_total"),
            "custom-registry families must still be present after the merge"
        );
    }

    #[test]
    fn counter_increments() {
        let m = KisekiMetrics::new();
        m.raft_entries_total.inc();
        m.raft_entries_total.inc();
        assert_eq!(m.raft_entries_total.get(), 2);
    }

    #[test]
    fn histogram_observes() {
        let m = KisekiMetrics::new();
        m.raft_commit_latency
            .with_label_values(&["shard-1"])
            .observe(0.005);
        let output = m.encode();
        assert!(output.contains("shard-1"));
    }

    #[test]
    fn gateway_request_counter() {
        let m = KisekiMetrics::new();
        m.gateway_requests_total
            .with_label_values(&["PUT", "200"])
            .inc();
        m.gateway_requests_total
            .with_label_values(&["GET", "404"])
            .inc();
        let output = m.encode();
        assert!(output.contains("PUT"));
        assert!(output.contains("GET"));
    }

    /// ADR-050 D10. An alert on the free space of a disk that was taken out would never end.
    #[test]
    fn the_series_of_a_device_that_is_gone_end() {
        let metrics = KisekiMetrics::new();
        let device = |n, used_bytes, total_bytes| DeviceUsage {
            device_id: [n; 16],
            medium: kiseki_block::DetectedMedium::NvmeSsd,
            used_bytes,
            total_bytes,
            takes_data: true,
        };
        let series = || {
            let all = metrics.encode();
            let of_devices = all
                .lines()
                .filter(|l| l.starts_with("kiseki_pool_device_cap"));
            let all_free = of_devices.filter(|l| l.contains("free"));
            let values = all_free.map(|l| l.rsplit(' ').next().unwrap().to_owned());
            values.collect::<Vec<_>>()
        };
        let mut shown = BTreeSet::new();
        metrics.show_devices(&[device(1, 10, 100), device(2, 5, 50)], &mut shown);
        assert_eq!(series(), ["90", "45"]);
        assert_eq!(metrics.storage_tier_fast_total.get(), 150);
        // The first is emptied, then the second is not there after a restart.
        metrics.show_devices(&[device(1, 0, 0), device(2, 15, 50)], &mut shown);
        assert_eq!(series(), ["35"]);
        assert_eq!(metrics.storage_tier_fast_used.get(), 15);
        metrics.show_devices(&[], &mut shown);
        assert_eq!(series(), [""; 0]);
        assert_eq!(metrics.storage_tier_fast_total.get(), 0);
    }

    #[test]
    fn gauge_set_and_read() {
        let m = KisekiMetrics::new();
        m.transport_connections_active.set(42);
        assert_eq!(m.transport_connections_active.get(), 42);
    }

    /// GH #109: `/health` is 503 until the node holds the system master
    /// key, then 200.
    #[test]
    fn health_is_not_ready_without_the_master_key() {
        let ready = std::sync::atomic::AtomicBool::new(false);
        assert_eq!(
            health_status(&ready).0,
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        ready.store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(health_status(&ready), (axum::http::StatusCode::OK, "OK"));
    }

    use kiseki_audit::testing::RefusingAudit;

    /// D29d(d), route (a): the I-A3 downgrade applies only once its
    /// record is committed.
    #[tokio::test]
    async fn the_audit_downgrade_applies_only_once_recorded() {
        let opted_in = || crate::web::auth::AuthConfig {
            audit_cross_tenant_read: true,
            ..Default::default()
        };
        let refusing: crate::web::admin_extra::AuditHandle = std::sync::Arc::new(RefusingAudit);
        let auth = opted_in();
        emit_cross_tenant_audit_posture(&auth, Some(&refusing), 1);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !auth.cross_tenant_read_permitted(),
            "the downgrade applied without its record"
        );

        // 2d-3c: a log that commits later (a group still electing) applies
        // the downgrade once it does, instead of switching it off for good.
        let log = std::sync::Arc::new(kiseki_audit::store::AuditLog::new());
        let handle: crate::web::admin_extra::AuditHandle = log.clone();
        let auth = opted_in();
        emit_cross_tenant_audit_posture(&auth, Some(&handle), 1);
        let started = std::time::Instant::now();
        while !auth.cross_tenant_read_permitted() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "never applied"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(kiseki_audit::AuditOps::total_events(log.as_ref()), 1);
    }

    /// Refuses the first commit, then commits: a group that elects late.
    struct LateLog(std::sync::atomic::AtomicBool, kiseki_audit::store::AuditLog);

    impl kiseki_audit::AuditOps for LateLog {
        fn append(&self, e: kiseki_audit::AuditEvent) {
            self.1.append(e);
        }
        fn query(&self, q: &kiseki_audit::AuditQuery) -> Vec<kiseki_audit::AuditEvent> {
            self.1.query(q)
        }
        fn tip(&self, t: Option<kiseki_common::ids::OrgId>) -> kiseki_common::ids::SequenceNumber {
            self.1.tip(t)
        }
        fn total_events(&self) -> usize {
            self.1.total_events()
        }
        fn tenant_export(&self, t: kiseki_common::ids::OrgId) -> Vec<kiseki_audit::AuditEvent> {
            self.1.tenant_export(t)
        }
        fn append_committed<'a>(
            &'a self,
            e: kiseki_audit::AuditEvent,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<(), kiseki_audit::error::AuditError>>
                    + Send
                    + 'a,
            >,
        > {
            if self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
                self.1.append(e);
                Box::pin(std::future::ready(Ok(())))
            } else {
                Box::pin(std::future::ready(Err(
                    kiseki_audit::error::AuditError::Unavailable,
                )))
            }
        }
    }

    /// 2d-3c: a refused first attempt is retried, and the downgrade
    /// applies once the record commits.
    #[tokio::test]
    async fn the_audit_downgrade_record_is_retried_until_committed() {
        let late = std::sync::Arc::new(LateLog(
            std::sync::atomic::AtomicBool::new(false),
            kiseki_audit::store::AuditLog::new(),
        ));
        let handle: crate::web::admin_extra::AuditHandle = late.clone();
        let auth = crate::web::auth::AuthConfig {
            audit_cross_tenant_read: true,
            ..Default::default()
        };
        emit_cross_tenant_audit_posture(&auth, Some(&handle), 1);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!auth.cross_tenant_read_permitted(), "refused at first");
        let started = std::time::Instant::now();
        while !auth.cross_tenant_read_permitted() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "never retried"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(kiseki_audit::AuditOps::total_events(&late.1), 1);
    }
}
