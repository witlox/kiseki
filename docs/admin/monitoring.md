# Monitoring & Observability

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

Kiseki provides three observability pillars: metrics (Prometheus),
structured logging (tracing), and distributed traces (OpenTelemetry).
All three are tenant-aware, respecting the zero-trust boundary between
cluster admin and tenant admin (ADR-015).

---

## kiseki-admin: operator visibility

`kiseki-admin` exposes operator-facing diagnostics over the metrics
HTTP port. Every command supports `--json` for machine consumption.

| Command | Surface |
|---------|---------|
| `kiseki-admin status` | Cluster health summary |
| `kiseki-admin nodes` | Per-node health + metrics |
| `kiseki-admin events [--severity S] [--hours N]` | Event log |
| `kiseki-admin history [--hours N]` | Cluster-wide metric time series |
| `kiseki-admin shards` | Per-shard leader map (ADR-008 rev 2) |
| `kiseki-admin forwarding` | Stale-leader redirect counters |
| `kiseki-admin audit query [--tenant T] [--type X] [--limit N] [--from S]` | Compliance audit trail (ADR-009) |
| `kiseki-admin keys status` | System key epochs the node holds |
| `kiseki-admin config show [--node N | --all]` | Runtime env-var knobs |
| `kiseki-admin drain status` | Drains in progress |

The [web page](dashboard.md) shows much of this too, and has more on devices, quotas and holds.

---

## Prometheus metrics

Every `kiseki-server` node exposes Prometheus metrics in text exposition
format on the metrics HTTP port.

### Endpoint

```
GET http://<node>:9090/metrics
```

### Registered metrics

The registry is built in `crates/kiseki-server/src/metrics.rs`. Being
registered is not the same as being populated: a metric whose field is
never updated stays at 0 (counters) or exports no series at all
(labelled vectors with no label values set). The two tables below
separate them; checked 2026-12-15 by grepping every update site of
each `ServerMetrics` field.

**Populated** (updated on a live code path):

| Metric name | Type | Labels | Description |
|-------------|------|--------|-------------|
| `kiseki_chunk_write_bytes_total` | Counter | (none) | Chunk bytes written through the gateway. |
| `kiseki_chunk_read_bytes_total` | Counter | (none) | Chunk bytes read through the gateway. |
| `kiseki_chunk_persistent_write_phase_duration_seconds` | Histogram | `phase` | Persistent chunk-store write phases (`dedup_check`, `extent_io`, `save_meta`, `device_sync`). |
| `kiseki_gateway_requests_total` | Counter | `method`, `status` | **S3** request count by method and HTTP status. NFS and native requests are not counted. |
| `kiseki_quota_refused_total` | Counter | `what` | Requests refused because of a tenant's [quota](../api/cli.md#quota). `capacity`: it would have more bytes than it may. `data-ops` and `metadata-ops`: it asked for more operations in this second than it may; clients ask again, so one request can count many times. |
| `kiseki_gateway_request_duration_seconds` | Histogram | `method` | **S3** request duration. Buckets: 1 ms to 5 s. |
| `kiseki_native_topology_stale_leader_redirects_total` | Counter | `protocol`, `tenant` | Stale-leader redirects (S3 307s). |
| `kiseki_native_writes_unattributed_total` | Counter | `tenant` | Native writes accepted without `workflow_ref` under the default policy (I-NG19, ADR-042 §12; added 2026-12-20). |
| `kiseki_native_tokens_refused_total` | Counter | (none) | Requests on the native API whose identity token does not hold (ADR-059). The reason is in the log, without the token. |
| `kiseki_identity_provider_keys_age_seconds` | Gauge | `tenant` | Since the signing keys of the tenant's identity providers were last fetched, all of them, or since this node leads if it has not fetched any. Only on the node that leads the control plane, and only where it may fetch (`KISEKI_IDP_FETCH_HOSTS`). More than about 4,000 means that fetches fail. |
| `kiseki_identity_provider_fetch_failures_total` | Counter | | Fetches of these keys that failed. The reason is in that node's log. Alert on this one: the age starts again at 0 when another node leads. |
| `kiseki_native_cxi_attestation_throttled_total` | Counter | `reason` | Who connected to the [sealed link](configuration.md#sealed-link) and was not served because of a limit: `rate_limit`, `source_cooldown`, `queue_full`, `too_many_links`, `oversize` (I-NG26). |
| `kiseki_native_sealed_link_refused_total` | Counter | `reason` | Who had no good ticket there (`unknown_ticket`), did not prove the tenant (I-NG25), or said nothing (`silent`; `pushed_out` if newer connections took the place, so many of those are a flood). `chain` is a certificate that is not valid now, is revoked, or is not of the cluster's CA. What is wrong with a good certificate's proof is in the audit log too. |
| `kiseki_native_cxi_verify_queue_depth` | Gauge | (none) | Checks that wait for their turn. Near `KISEKI_NATIVE_CXI_VERIFY_QUEUE_DEPTH` for long: raise the limits, or find out who connects. |
| `kiseki_native_cxi_verify_duration_seconds` | Histogram | (none) | How long such a check takes. |
| `kiseki_native_stream_cap_rejected_total` | Counter | (none) | Native streaming writes (`PutObjectStream`, `PutPart`) refused at the per-tenant concurrent-stream cap (I-NG11; added 2026-12-20). No tenant label. |
| `kiseki_storage_device_used_bytes` / `kiseki_storage_device_total_bytes` | Gauge | (none) | This node's chunk-store device pool usage and size. |
| `kiseki_storage_tier_{fast,bulk,cold}_{used,total}_bytes` | Gauge | (none) | Per-tier usage and size on this node. |
| `kiseki_shard_inline_threshold_reason` | Gauge | `reason` | Shards that this node leads, by why their inline threshold is what it is: `normal`, `soft_limit`, `hard_limit`, `floor`, `log_rate`. Alert on `hard_limit` above 0 ([capacity](../operations/capacity.md#dynamic-inline-threshold-adr-030)). |
| `kiseki_shard_splits_by_itself_total` | Counter | `reason` | Splits that this node has begun by itself, by why: `objects`, `bytes`, `writes`, `nodes`. |
| `kiseki_shards_not_split` | Gauge | `reason` | Shards that are to be split and are not, by [what is against it](cluster-management.md#splits-that-begin-by-themselves). Only on the node that leads the control plane. |
| `kiseki_shard_merges_by_itself_total` | Counter | (none) | Merges that this node has begun by itself. |
| `kiseki_shards_not_merged` | Gauge | `reason` | Pairs of shards that are to be merged and are not, by [what is against it](cluster-management.md#merges-that-begin-by-themselves). Only on the node that leads the control plane. |
| `kiseki_shard_votes_moved_total` | Counter | `change` | Votes that a node got (`given`) or gave up (`taken`) because of its disk, in shards that this node leads. |
| `kiseki_shards_on_slow_disks` | Gauge | `reason` | Shards that this node leads and that have too few voters, or no leader, on fast disks, by [what is against a change](cluster-management.md#votes-that-leave-slow-disks). |
| `kiseki_shard_splits_stuck` | Gauge | (none) | Splits and merges that have been reserved for more than 10 minutes and are neither made nor given up. Alert on it above 0. |
| `kiseki_merged_shards_open` | Gauge | (none) | Shards that were merged into another one and are still open, because a node needs their logs or does not answer ([merges](cluster-management.md#shard-merge)). Only on the node that leads the control plane. |
| `kiseki_merged_shards_closed_total` | Counter | (none) | Merged shards that this node has closed as leader of the control plane. |
| `kiseki_clock_skew_seconds` | Gauge | `peer` | How far the clock of each other node was from this node's at its last answer; it is asked every 10 s, and a node that never answered has no value. Over 0.5 the node logs a warning. Over 5, the slower node refuses the tokens that the faster one gave its clients (`503`), and over 20 also its writes. |
| `kiseki_clock_unsync` | Gauge | — | 1 while this node's clock differs by more than 0.5 s from those of more than half of the others, down ones included: look at its time service. |
| `kiseki_memory_exposed` | Gauge | `sign` | 1 while somebody may get at the keys in the memory of this server: `debugger`, `core_dumps`, `readable`, `preloaded`. 0 is the only good value; see [Key management](key-management.md) |
| `kiseki_replaced_objects_waiting` | Gauge | (none) | Objects that another one has replaced, in the shards that this node leads, and that have not left yet ([why space does not come back](../operations/troubleshooting.md)). It falls by itself; if it does not, look for a retention hold. What [HIPAA keeps](key-management.md#what-hipaa-keeps) for six years is not in it. |
| `kiseki_replaced_objects_removed_total` | Counter | (none) | Such objects that this node has removed. |
| `kiseki_small_objects_freed_total` | Counter | (none) | Small objects whose bytes this node has freed, because no object has them any more. |
| `kiseki_chunks_sealed_again_total` | Counter | (none) | Chunks that this node sealed again under a later system key and that have nothing under the old one any more ([retiring old epochs](key-management.md#retiring-old-epochs)). |
| `kiseki_chunks_under_retiring_keys` | Gauge | (none) | While old epochs are being retired: chunks of the shards that this node leads which it had to leave under them, and at least 1 until it has looked at all of them. The log says why. 0 on all nodes does not mean that the old key can go. |
| `kiseki_logs_with_retiring_keys` | Gauge | (none) | While old epochs are being retired: shards of which this node's copy of the log still has something under them, and at least 1 until it has looked at all of them. If it does not fall, a node of the shard is away or behind, or a read pin holds on. On a server alone it stays at 1. |
| `kiseki_small_objects_under_retiring_keys` | Gauge | (none) | The same for this node's small objects. It looks at them when its logs are through, and says 1 until then. |
| `kiseki_small_objects_sealed_again_total` | Counter | (none) | Small objects that this node sealed again under a later system key. |
| `kiseki_orphan_chunks_freed_total` | Counter | (none) | Chunks that no object ever had, freed on this node. |
| `kiseki_own_key_failing_seconds` | Gauge | (none) | For how long this node has needed [the key of a tenant's own provider](key-management.md#external-kms-providers-adr-028) and not got it, the longest if there are several. While it is not 0 no node can free small objects and orphans, of any tenant. The log names the tenant. |
| `kiseki_own_key_questions_total` | Counter | `outcome=opened\|refused\|no_answer\|wrong` | Questions of this node to such providers, by how they ended. |
| `kiseki_pool_device_capacity_bytes` | Gauge | `pool`, `device_id`, `kind=total\|used\|free` | Per-device capacity, refreshed periodically. |

**Registered, not yet populated** — do not alert on these; they read
0 or are absent:

| Metric name | Why it is empty |
|-------------|-----------------|
| `kiseki_raft_commit_latency_seconds` | no observe call |
| `kiseki_raft_entries_total` | no increment |
| `kiseki_chunk_ec_encode_seconds` | no observe call |
| `kiseki_pool_capacity_total_bytes`, `kiseki_pool_capacity_used_bytes` | labelled gauge, no label values ever set — no series exported |
| `kiseki_pool_device_errors_total` | no increment |
| `kiseki_transport_connections_active`, `kiseki_transport_connections_idle` | never set |
| `kiseki_shard_delta_count` | never set |
| `kiseki_key_rotation_total` | no increment |
| `kiseki_crypto_shred_total` | no increment (crypto-shred itself has no production caller) |

Recorded in §2 of
[`2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).
Other crates register further families (Raft transport, fabric, log,
key manager, composition, block); this page does not audit them.

### Metric scoping (zero-trust)

Per ADR-015, metric scoping respects the zero-trust boundary:

- **Cluster admin sees**: Aggregated metrics, per-node metrics, system
  health. Per-tenant metrics are anonymized (tenant_id replaced with
  opaque hash) unless the cluster admin has approved access for that
  tenant.
- **Tenant admin sees**: Their own tenant's metrics via the tenant audit
  export.
- **No metric exposes**: File names, directory structure, data content,
  or access patterns attributable to a specific tenant (without
  approval).

### Metric cardinality

Metric cardinality is intended to be bounded: label values drawn from
fixed sets (shard IDs, pool names, HTTP methods, strategy names), with
no file paths or user identifiers. One shipped exception:
`kiseki_native_topology_stale_leader_redirects_total` carries a
`tenant` label, so it grows with the tenant count and exposes tenant
IDs to anyone who can scrape `/metrics` (which is unauthenticated).
The tenant-anonymisation scheme described above is the ADR-015 design;
this page has not verified that it is applied.

---

## Structured logging

Kiseki uses the `tracing` crate for structured logging. Every log event
is a structured record with typed fields.

### Configuration

| Variable | Default | Description |
|----------|---------|-------------|
| `RUST_LOG` | `info` | Filter directive. Supports per-module granularity. |

Output is human-readable text only (`tracing_subscriber::fmt` in
`kiseki-server/src/telemetry.rs`). A `KISEKI_LOG_FORMAT` variable is
not read.

### Filter examples

```bash
# Default: info-level for all Kiseki modules
RUST_LOG=kiseki=info

# Debug for the Raft subsystem, info for everything else
RUST_LOG=kiseki_raft=debug,kiseki=info

# Trace-level for the chunk subsystem (very verbose)
RUST_LOG=kiseki_chunk=trace,kiseki=info

# Warnings only (quiet)
RUST_LOG=warn
```

### Structured log output

JSON log output is **not implemented**. For structured aggregation,
ship spans via OTLP (below) or parse the text format in your log
pipeline.

### Log levels

| Level | Usage |
|-------|-------|
| `ERROR` | Unrecoverable failures, invariant violations, data loss events. |
| `WARN` | Recoverable issues, degraded state, approaching capacity limits. |
| `INFO` | Significant state changes: leader election, key rotation, shard split, node join/leave. |
| `DEBUG` | Detailed operational events: individual RPCs, cache hits/misses, EC operations. |
| `TRACE` | Wire-level detail: Raft message contents, HKDF inputs, bitmap operations. |

### Security in logs

- Tenant-identifying fields (tenant_id, namespace) are present for
  correlation.
- Content fields (file names, chunk plaintext, key material) are never
  logged (I-K8).
- Logs ship to the same audit/observability pipeline.

---

## Distributed tracing (OpenTelemetry)

Kiseki uses OpenTelemetry for distributed tracing across the full
write/read path.

### Configuration

| Variable | Default | Description |
|----------|---------|-------------|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | (none) | OTLP gRPC endpoint. Example: `http://jaeger:4317`. When not set, tracing is disabled. |
| `OTEL_SERVICE_NAME` | `kiseki-server` | Service name in traces. |
| `OTEL_TRACES_SAMPLER_ARG` | `1.0` | Sampling rate (1.0 = 100%, 0.1 = 10%). Reduce in production for high-throughput workloads. |

### Trace propagation

Every write/read path carries a trace ID via OpenTelemetry context
propagation. Traces span:

```
client -> gateway -> composition -> log -> chunk -> view
```

For the native client path:

```
client (FUSE) -> transport -> composition -> log -> chunk
```

### Jaeger integration

The development Docker Compose stack includes Jaeger for trace
visualization:

- **Jaeger UI**: `http://localhost:16686`
- **OTLP gRPC receiver**: `localhost:4317`

### Trace scoping

Traces respect the zero-trust boundary:

- **Tenant-scoped traces** are visible only to the tenant admin (via
  tenant audit export).
- **Cluster admin** sees system-level spans. No tenant content appears
  in span attributes visible to the cluster admin.
- Trace overhead is approximately 1-2% on the data path (acceptable for
  production).

---

## Event store

Each node keeps events in memory (lost on restart). Events are categorized
and severity-tagged.

**What is emitted today** (`kiseki-server/src/web/`): in the category `node`,
one event each time a node changes as this node sees it. It does not answer
(error), it answers and has no system master key yet (warning), or it is well
again (info).

Every other category below is accepted by the query API but has no
producer, so queries for it return nothing.

### Event categories (specified)

| Category | Events |
|----------|--------|
| `node` | Node join, node leave, node unreachable, node recovered. |
| `shard` | Shard created, shard split, shard maintenance entered/exited. |
| `device` | Device added, device failed, SMART warning, evacuation started/completed. |
| `tenant` | Tenant created, tenant deleted, quota changed. |
| `security` | Auth failure, cert revocation, crypto-shred. |
| `admin` | Maintenance mode toggle, tuning parameter change. |
| `gateway` | Protocol errors, connection surge, rate limiting. |
| `raft` | Leader election, membership change, snapshot transfer. |

### Event severities

| Severity | Description |
|----------|-------------|
| `info` | Normal operations. |
| `warning` | Attention needed, but system is operating. |
| `error` | Failure requiring investigation. |
| `critical` | Immediate action required (data at risk, quorum lost). |

### Event API

```bash
# All events from the last 3 hours
curl http://node1:9090/admin/events

# Errors from the last hour
curl 'http://node1:9090/admin/events?severity=error&hours=1'

# Device events, last 50
curl 'http://node1:9090/admin/events?category=device&limit=50'

# Security events from the last 24 hours
curl 'http://node1:9090/admin/events?category=security&hours=24'
```

### Historical metrics API

```bash
# Metric snapshots from the last 3 hours
curl http://node1:9090/admin/history

# Last 6 hours
curl 'http://node1:9090/admin/history?hours=6'
```

The history endpoint returns time-series data points suitable for
charting. The default retention is 3 hours in memory. For longer
retention, use Prometheus.

---

## Grafana integration

For production monitoring with alerting and long-term storage, configure
Prometheus to scrape Kiseki metrics and visualize with Grafana.

### Prometheus scrape configuration

```yaml
scrape_configs:
  - job_name: 'kiseki'
    scrape_interval: 15s
    static_configs:
      - targets:
          - 'node1:9090'
          - 'node2:9090'
          - 'node3:9090'
    metrics_path: '/metrics'
```

### Recommended Grafana dashboards

Build panels only on the **populated** metrics listed above.

**Cluster overview dashboard**:

- Cluster health (up/down per node, from Prometheus `up`)
- S3 request rate (rate of `kiseki_gateway_requests_total`)
- S3 latency p50/p99 (`kiseki_gateway_request_duration_seconds`)
- Chunk read/write throughput (rate of `kiseki_chunk_{read,write}_bytes_total`)
- Device utilization (`kiseki_storage_device_used_bytes` /
  `kiseki_storage_device_total_bytes`)

**Per-node dashboard**:

- Chunk write phase latency (`kiseki_chunk_persistent_write_phase_duration_seconds`)
- Per-tier fill (`kiseki_storage_tier_*_used_bytes` / `*_total_bytes`)
- Per-device fill (`kiseki_pool_device_capacity_bytes{kind="used"}` /
  `{kind="total"}`)

**Capacity dashboard**:

- Device and tier fill percentage over time
- Capacity trend (linear projection for capacity planning)

Raft commit latency, shard delta count, connection counts, key-rotation
and crypto-shred counts cannot be graphed yet — their metrics are
registered but not populated.

### Alerting rules

Recommended Prometheus alerting rules, on populated metrics only:

```yaml
groups:
  - name: kiseki
    rules:
      - alert: KisekiNodeDown
        expr: up{job="kiseki"} == 0
        for: 1m
        labels:
          severity: critical

      - alert: KisekiClockSkew
        expr: kiseki_clock_unsync == 1 or max by (instance) (kiseki_clock_skew_seconds) > 0.5
        for: 1m
        labels:
          severity: warning

      - alert: KisekiDeviceCapacityWarning
        expr: >
          kiseki_storage_device_used_bytes / kiseki_storage_device_total_bytes > 0.75
        for: 5m
        labels:
          severity: warning

      - alert: KisekiDeviceCapacityCritical
        expr: >
          kiseki_storage_device_used_bytes / kiseki_storage_device_total_bytes > 0.85
        for: 1m
        labels:
          severity: critical

      - alert: KisekiPoolDeviceCapacityCritical
        expr: >
          kiseki_pool_device_capacity_bytes{kind="used"}
            / ignoring(kind) kiseki_pool_device_capacity_bytes{kind="total"} > 0.85
        for: 1m
        labels:
          severity: critical

      - alert: KisekiS3LatencyHigh
        expr: >
          histogram_quantile(0.99, rate(kiseki_gateway_request_duration_seconds_bucket[5m])) > 1
        for: 5m
        labels:
          severity: warning
```

The 75 % / 85 % thresholds follow the NVMe/SSD Warning/Critical
boundaries in [Capacity Planning](../operations/capacity.md#pool-capacity-thresholds);
use 85 % / 92 % for HDD. Do not use the previously documented
`kiseki_pool_capacity_*` or `kiseki_raft_commit_latency_seconds`
expressions — they evaluate to an empty vector and never fire.

Note: `/metrics` is served without authentication on the metrics
port ([REST](../api/rest.md#authentication-tiers) lists it as "open"). Restrict that port to the
monitoring network.
