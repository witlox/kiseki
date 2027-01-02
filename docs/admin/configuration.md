# Configuration Reference

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

Kiseki is configured through environment variables. The server also
writes state files it manages itself (for example the ADR-049
`kiseki-tier-paths.json` pointer). Most variables have a default, but
not all defaults are safe for production — `KISEKI_DATA_DIR` in
particular. Variables are grouped by function below.

---

## Network addresses

| Variable | Default | Description |
|----------|---------|-------------|
| `KISEKI_DATA_ADDR` | `0.0.0.0:9100` | Listen address for data-path gRPC (log, chunk, composition, view, discovery). |
| `KISEKI_ADVISORY_ADDR` | `0.0.0.0:9101` | Listen address for the Workflow Advisory gRPC service. Runs on a dedicated tokio runtime, isolated from the data path (ADR-021). |
| `KISEKI_S3_ADDR` | `0.0.0.0:9000` | Listen address for the S3 HTTP gateway. |
| `KISEKI_NFS_ADDR` | `0.0.0.0:2049` | Listen address for the NFS gateway (v3 + v4.2). |
| `KISEKI_SHARDS_BY_ITSELF` | (unset) | `off`: this node begins no [split](cluster-management.md#splits-that-begin-by-themselves) or [merge](cluster-management.md#merges-that-begin-by-themselves) by itself when it leads the control plane, and [no vote moves](cluster-management.md#votes-that-leave-slow-disks) in a shard in which it votes. For the whole cluster use `kiseki-admin shards by-itself off`. |
| `KISEKI_SYSTEM_DISK_KIND` | (unset) | `fast` or `slow`: what the disk of `KISEKI_DATA_DIR` is, for the [votes that leave slow disks](cluster-management.md#votes-that-leave-slow-disks). Unset, the kernel is asked whether it rotates. Set it on virtual disks, which often say that they do. The node does not start with another value. |
| `KISEKI_MGMT_ADDR` | (unset) | Listen address for the cluster management gRPC services: `ControlService`, `KeyManagerService`, `AdminService`, `StorageAdminService`. Set it to an address on the management network to take these off the data fabric (ADR-026). Unset, they share `KISEKI_DATA_ADDR` and the node logs a warning. Must differ from `KISEKI_DATA_ADDR`. On a multi-node cluster every node needs `KISEKI_MGMT_PEERS` as well. Point `kiseki-admin` and other admin clients at this address. The tenant management plane and audit forwarding are not split yet (D38b S3, S4). |
| `KISEKI_MGMT_PEERS` | (unset) | `id=host:port,...` of the other nodes' management listeners. Required with `KISEKI_MGMT_ADDR` on a multi-node cluster: followers forward retention holds, splits and merges to the leader there. A node refuses to start if a Raft voter is missing from it. |
| `KISEKI_METRICS_ADDR` | `0.0.0.0:9090` | Listen address for Prometheus metrics (`/metrics`), health endpoint (`/health`) and the JSON for operators (`/admin`). On a cluster without TLS also the [web page](dashboard.md) (`/ui`). |
| `KISEKI_UI_ADDR` | (unset) | Listen address for the [web page](dashboard.md) on a cluster with TLS, for the certificates of cluster admins and SREs, such as `0.0.0.0:9443`. Use the same port on every node. Unset, a cluster with TLS has no web page. Without TLS it does nothing. |
| `KISEKI_RAFT_ADDR` | `0.0.0.0:9300` | Listen address for Raft consensus traffic between nodes. |

All addresses accept the `host:port` format. Use `0.0.0.0` to bind to
all interfaces or a specific IP to restrict to one network.

---

## Cluster membership

| Variable | Default | Description |
|----------|---------|-------------|
| `KISEKI_NODE_ID` | `0` | Unique integer identifier for this node within the cluster. Must be stable across restarts. Required for a cluster: the node runs the multi-node Raft path only when `KISEKI_NODE_ID > 0` **and** `KISEKI_RAFT_PEERS` lists more than one peer; otherwise it silently starts as a single-node deployment. |
| `KISEKI_RAFT_PEERS` | (empty) | Comma-separated list of `id=host:port` pairs for all Raft voters. Example: `1=node1:9300,2=node2:9300,3=node3:9300`. Must be identical on every node. A malformed entry (no `=`, or a non-integer id), a repeated id, or a host that is neither a host name nor an IPv4 address stops the node at startup. With more than one voter, a voter listed by IP address, or two voters sharing a host, is refused under the production profile and logged as a warning under `dev` and `test` (D32a: a node's identity is its FQDN). |
| `KISEKI_BOOTSTRAP` | `false` | When `true`, the node creates an initial shard on first start. Set to `true` on exactly one node during initial cluster formation, then set back to `false`. |
| `KISEKI_GATEWAY_READ_RETRY_BUDGET_MS` | `1000` | How long, in milliseconds, a read waits for this node to catch up, once before it looks at its store and once after. `1000` is also the maximum: HIPAA allows a read to be 2 s old (I-K9). |
| `KISEKI_MEMBER_BEHIND_DELTAS` | `100000` | A shard's log keeps what a member that can be reached has not applied yet, in memory at every member. If a member lacks more deltas than this, the shard's leader warns once a minute and lists it in the gauge `kiseki_log_member_behind_deltas` (labels `shard`, `member`), until it has caught up. |
| `KISEKI_PRUNE_MEMBER_WAIT_S` | `86400` | How long, in seconds, a shard keeps its log for a member that cannot be reached. After that the log is pruned without it, as long as a majority of the shard's voters have the data, and the member takes the shard's records from a peer when it comes back. It takes the bytes of small objects (stored inline) that it missed from the other members too; until it has them, a drain does not count it as a copy, and `small_objects_missing_upto` at `GET /cluster/shards/{id}/leader` is set. `0` waits for ever, and the logs then grow until the node returns or is drained. A member that can be reached is always waited for, and so is one that `KISEKI_RAFT_PEERS` of the leader does not list: drain a node before you take it out of that list. Set the wait well above the time a restart takes; one left out too early only has more to transfer. Set it alike on every node; the shard's leader applies its own value, counting from when it last heard from the member, so a change of leader starts the wait again. The counter `kiseki_log_prune_member_left_out_total` and a warning name the members left out. |

---

## Storage

| Variable | Default | Description |
|----------|---------|-------------|
| `KISEKI_DATA_DIR` | (unset — **in-memory mode**) | Root directory for persistent state. Contains the Raft log (`raft/`), key epochs (`keys/epochs/`), chunk metadata (`chunks/meta/`), composition metadata (`metadata/compositions/`), persistent views (`metadata/views/`), tuning parameters (`tuning/`), and inline small-file content (`small/objects/`) — unless an ADR-049 tier-pointer file relocates some of them (see below). Must reside on a low-latency device (NVMe or SSD strongly recommended; HDD triggers a boot warning). |

> **Warning — `KISEKI_DATA_DIR` has no default.** When it is unset the
> node keeps every store in memory (the boot log says
> `log store: in-memory (no persistence)`, `chunk store: in-memory (no persistence)`,
> `key manager: in-memory (ephemeral)`) and loses all data on restart.
> `/var/lib/kiseki` is the conventional value, not a default. Always set it.

> **Warning — not all state stays under `KISEKI_DATA_DIR`.** The ADR-049
> tier resolver may open the small-object, intent, composition and
> chunk-metadata stores at `<mount>/kiseki/<tier>` on a different mount.
> Its built-in policy prefers any writable NVMe/SSD mount over the data
> directory, and a root-run process can write `/`. In a container that is
> the writable layer, lost on redeploy. ADR-049 rev 7 (tier paths must be
> persistent) is **specified, not built** —
> [escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-12-adr049-tier-resolver-picks-unusable-mounts.md).
> Run as a non-root user and inspect `$KISEKI_DATA_DIR/kiseki-tier-paths.json`
> after first boot.

### Data directory layout

Every persistent store is a **fjall database, which is a directory, not
a file** (ADR-022 rev-7 removed the last `.redb` path; see
[ADR-022](../decisions/adr/022-storage-backend.md)). The only entry
below that is a single file is the file-backed chunk device.

```
KISEKI_DATA_DIR/
  raft/                     Raft logs — one fjall database per shard
    log/shard-<uuid>/         single-node log store (rev-6)
    shard-<uuid>/             clustered per-shard log store
    cluster_control/          control-plane Raft log
  keys/epochs/              Key epoch metadata (<10 MB)
  chunks/meta/              Chunk + fragment extent index (scales with file count)
  chunks/data.dev           File-backed chunk device — only when
                            KISEKI_RAW_DEVICES is unset (a file, not a directory).
                            The order of KISEKI_RAW_DEVICES does not matter. A dead
                            device may be left out, and a new one added: the node
                            starts, and chunks on the dead one are repaired from
                            other nodes. Do not leave out the last one: without
                            KISEKI_RAW_DEVICES the chunks go into this file. Put a
                            new, empty device in its place
  small/objects/            Small-file encrypted content (capacity-managed).
                            Relocated to <resolved SmallObject mount>/kiseki/small-object/
                            when an ADR-049 tier-pointer file resolves that tier.
  metadata/compositions/    Composition metadata (ADR-040)
  metadata/views/           Persistent view store
  tuning/                   ADR-025 tuning parameters
  <shard-uuid>/intents/     Per-shard intent store (clustered deployments)
  kiseki-tier-paths.json    ADR-049 pointer file: where each tier was opened
```

`small/objects/`, `<shard-uuid>/intents/`, `metadata/compositions/` and
`chunks/meta/` are the fallback locations. When the pointer file names a
resolved mount for the `small_object`, `intent_store`,
`composition_meta` or `chunk_meta` tier, that store opens at
`<mount>/kiseki/<tier>` instead. The Raft log always stays under
`raft/`.

**Upgrading from a pre-rev-7 data directory**: the node *refuses to
start* if it finds `metadata/views.redb` or `tuning/tuning.redb` beside
the new directories, rather than silently starting from an empty view
set or reverting every tuning parameter to its default. Pre-1.0 no
migration tool ships (ADR-004) — the boot error names the file and the
resolution.

---

## TLS / mTLS

| Variable | Default | Description |
|----------|---------|-------------|
| `KISEKI_CA_PATH` | (none) | Path to the Cluster CA certificate (PEM). Required for production. When set, all gRPC connections require mTLS. |
| `KISEKI_CERT_PATH` | (none) | Path to this node's TLS certificate (PEM), signed by the Cluster CA. |
| `KISEKI_KEY_PATH` | (none) | Path to this node's TLS private key (PEM). Never logged, printed, or transmitted. |
| `KISEKI_CRL_PATH` | (none) | Path to a CRL file (PEM). Checked by some listeners only — see the warning below. |

TLS is enabled only when `KISEKI_CA_PATH`, `KISEKI_CERT_PATH` and
`KISEKI_KEY_PATH` are all set; otherwise the server runs without TLS.
This is acceptable for development but must not be used in production.

> **Warning — certificate revocation is partial.** With TLS configured
> and `KISEKI_CRL_PATH` set (re-checked 2026-12-16, GH #339):
>
> - The S3, NFS (TLS mode), pNFS DS, fabric TCP-framed, data-path gRPC
>   (native gRPC binding and gRPC fabric) and advisory gRPC listeners
>   refuse a client certificate the CRL revokes.
> - A node whose CA, certificate, key or CRL cannot be read or parsed
>   refuses to start. These listeners no longer fall back to plaintext.
> - The Raft listener (control plane, shard groups, intent and watermark
>   channels) requires mTLS with a storage-node certificate
>   (`spiffe://cluster/fabric/<id>`) and applies the CRL. `<id>` is the
>   node's FQDN, spelled as its `KISEKI_RAFT_PEERS` entry spells the host.
>   Under production, a node whose certificate does not bind to its own
>   voter refuses to start. Without TLS
>   configured it stays plaintext.
> - The advisory TCP stream (`KISEKI_ADVISORY_STREAM_ADDR`) and the native
>   TCP-framed binding (`KISEKI_NATIVE_TCP_ADDR`) terminate TLS with the
>   same CA and CRL. Before 2026-12-17 the advisory stream was plaintext
>   and the TCP-framed binding did not start when TLS was configured.
> - The keyserver applies the CRL to inbound Raft connections and to its
>   gRPC listener (since 2026-12-17; before, its gRPC listener did not).
> - The CRL is read once, at start-up. A revocation published later takes
>   effect when each node and keyserver restarts.

---

## Sealed link

For clients that [decrypt what they read](../api/cli.md#client-keys). The keys come over TLS, and the
sealed content over a connection without TLS, for networks whose cards have none (ADR-056). **Tested over TCP, never
run on CXI.** Without such a card there is little to gain: each end checks or makes a seal, 6.5 ms for 64 MiB in our measurement (in memory, one machine), where TLS would encrypt and decrypt.

| Variable | Default | What |
|---|---|---|
| `KISEKI_NATIVE_SEALED_ADDR` | none: no sealed link | Where the node listens, `HOST:PORT`. The cluster needs TLS, or the node does not start |
| `KISEKI_NATIVE_SEALED_ADVERTISE` | the same | What clients are told. Needed if the first is `0.0.0.0`, `[::]` or has port 0 |
| `KISEKI_NATIVE_SEALED_ROOM_BYTES` | 1 GiB | How much sealed content the node keeps in memory until it is sent, at least 256 MiB. An answer has up to 64 MiB. One tenant gets up to half of it, and one user of it up to a third if nobody else has any: at 1 GiB eight and five such answers at once |
| `KISEKI_NATIVE_SEALED_LINKS_PER_SOURCE` | 32 | Open links of a source |
| `KISEKI_NATIVE_CXI_ATTEST_RATE_PER_SOURCE` | 100 | New links of a source in any 60 s |
| `KISEKI_NATIVE_CXI_ATTEST_FAIL_THRESHOLD` | 10 | After so many failures one after another a source has to wait |
| `KISEKI_NATIVE_CXI_ATTEST_COOLDOWN_MS` | 60000 | For so long |
| `KISEKI_NATIVE_CXI_VERIFY_WORKERS` | 16 | Checks of certificates at once |
| `KISEKI_NATIVE_CXI_VERIFY_QUEUE_DEPTH` | 64 | Checks that may wait |

A source is a host and a tenant together. Where a hundred programs of one tenant read at once on one host, raise
the limits for links. Programs that share a certificate and show no token count as one user, wherever they run: a large
job needs more room at each node (`KISEKI_NATIVE_SEALED_ROOM_BYTES`; a hundred programs that each want 64 MiB at the same moment would need about 19 GiB), or a token for each program. Without room a
client asks again every second, and gives up after a minute. A node does not start with a value that it does not understand.

Clients need a certificate with an ECDSA key on P-256. Who listens on the link sees when and how much a tenant
reads, how long each piece is, which pieces are equal, and the client's certificate. What they record stays
openable with the keys of its chunks, also after a crypto-shred.

---

## Client-side cache (ADR-031)

A mount keeps what it reads on a disk if it is started with `--cache-dir`; its options, and what the
admins set with `kiseki-admin cache`, are in [Client Cache](../guide/client-cache.md). No variable
turns it on. `KISEKI_CACHE_POOL_ID` tells a mount which staged pool is for it.

Read by `kiseki-client mount` (I-CC12). They can only shorten a limit; a
longer value is taken as the default:

| Variable | Default | Meaning |
|----------|---------|---------|
| `KISEKI_KEY_HEALTH_INTERVAL_MS` | 30000 | How often the mount asks whether the tenant's key still exists |
| `KISEKI_MAX_DISCONNECT_SECONDS` | 300 | How long it keeps cached content without an answer |

### Cache behavior notes

- A mount that gets no answer about the tenant's key for longer than
  `KISEKI_MAX_DISCONNECT_SECONDS` drops its cached content and its unsent
  writes, and answers `EIO` until the key is confirmed again (I-CC6).
- After a crypto-shred it drops them within
  `KISEKI_KEY_HEALTH_INTERVAL_MS`, and answers `EIO` for good (I-CC12).

---

## Memory for unstored writes

| Variable | Default | Description |
|----------|---------|-------------|
| `KISEKI_WRITE_MEMORY_MB` | a sixth of the node's memory | How much the node holds of files that clients have written to and that are not stored yet, over NFS and from native mounts, for all namespaces together. One tenant gets at most half of it. |

The server holds a file whole while it has such writes, so **half of this
value is also the largest file that a client can write to** over NFS or a
native mount; a longer one is refused (`EFBIG`). When there is no room, the
server stores the files that it has held longest. A write waits up to 0.5 s
for that, and is then told to ask again (`NFS3ERR_JUKEBOX`, `NFS4ERR_DELAY`,
`EAGAIN`). The writes of one tenant get room in the order in which they came,
and the tenants take turns: whoever got none for longest is next. A write keeps
its place for 20 s, and keeps free room from other tenants for 6 s, or longer if
its client was slow to ask again. A native mount asks for 30 s; after that the program gets an error.

**Give it more than the files that one tenant writes to at the same time on
this node.** Otherwise they take turns, and at each turn a whole file is stored
and read again. A program that writes to two files by turns, with room for one,
changes files about once a second.

While a file is stored it takes up to twice its size on top, and another copy
if it is written to in that time. So at the worst, with all files being stored
at once, the node uses three to four times the limit: with the default, half to
two thirds of its memory. The default is taken from the smallest of the
machine's memory and the memory limits of the server's control groups.

## Metadata capacity (ADR-030)

These variables control the dynamic inline threshold for small-file
placement.

| Variable | Default | Description |
|----------|---------|-------------|
| `KISEKI_META_SOFT_LIMIT_PCT` | `50` | Normal operating ceiling for system disk metadata usage, as a percentage of system partition capacity. Exceeding this triggers inline threshold reduction. |
| `KISEKI_META_HARD_LIMIT_PCT` | `75` | Absolute maximum for system disk metadata usage. Exceeding this forces the inline threshold to the floor (128 bytes) and emits an alert via out-of-band gRPC (not Raft). |

The inline threshold determines whether a file's encrypted content is
stored in `small/objects/` (metadata tier, NVMe) or as a chunk
extent on a raw block device (data tier). The threshold is computed
per-shard as the minimum affordable threshold across all Raft voters,
clamped between 128 bytes (floor) and 64 KB (ceiling).

---

## Observability

| Variable | Default | Description |
|----------|---------|-------------|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | (none) | OpenTelemetry OTLP gRPC endpoint for distributed traces. Example: `http://jaeger:4317`. When not set, tracing is disabled. |
| `OTEL_SERVICE_NAME` | `kiseki-server` | Service name reported in traces. |
| `OTEL_TRACES_SAMPLER_ARG` | `1.0` | Sampling ratio (`1.0` = always on, `≤ 0` = always off). |
| `RUST_LOG` | `info` | Logging filter directive for the `tracing` crate. Supports per-module granularity. Examples: `kiseki=debug`, `kiseki_raft=trace,kiseki=info`, `warn`. |

Log output is always human-readable text (`tracing_subscriber::fmt`
in `kiseki-server/src/telemetry.rs`). A `KISEKI_LOG_FORMAT=json` switch
is **not implemented** — the variable is not read. For structured
export, use the OTLP endpoint above.

---

## Tuning parameters (runtime)

The following parameters are set at runtime via the `StorageAdminService`
gRPC API (`SetTuningParams` / `GetTuningParams`; CLI:
`kiseki-admin tuning show --control <node>:9100` and
`tuning set rebalance_rate_mb_s=MB/S`), for one node at a time, not via environment variables.

> **What ships:** only `rebalance_rate_mb_s` does something: an evacuation of
> a device keeps to it. `SetTuningParams` refuses a change of any other
> parameter with `UNIMPLEMENTED`, names it, and changes nothing. What is set
> is range-checked, recorded in the audit log with the admin's name (I-A6), and
> stored on the node that was asked. It is not replicated: set it on each node. The
> cadences are fixed or env-driven instead: chunk GC every
> `KISEKI_CHUNK_GC_INTERVAL_S` (default 60 s), which frees a chunk
> `KISEKI_CHUNK_RECLAIM_GRACE_S` (default 300 s, at least 60 s)
> after its last reference is gone or a write last asked for it, and the cross-node scrub
> every 600 s. The bytes of small objects have a round of their own, which begins
> `KISEKI_SMALL_GC_INTERVAL_S` (default 3600 s) after the last one ended: it looks for content that no object has,
> waits for the same grace period, looks again, and frees what still nobody has. An object that a write, an upload or a rename has replaced
> gives up what it has `KISEKI_REPLACED_KEEP_S` later (default and minimum: the grace period); until then the tenant's
> admin can bring it back with `kiseki-admin unnamed name`. Where HIPAA applies it stays [for six years](key-management.md#what-hipaa-keeps). A chunk that no object ever had (its write failed,
> or its upload was given up) goes after `KISEKI_ORPHAN_TTL_S` (default 86400 s), which must be the same on every node. A multipart upload
> is given up when its client aborts it, when the node that has it restarts, or after `KISEKI_UPLOAD_IDLE_S` (default 604800 s) without a new part or a completion. The table below is the ADR-025 specification;
> all of it but `rebalance_rate_mb_s` is **not built**.

### Cluster-wide tuning

| Parameter | Default | Range | Description |
|-----------|---------|-------|-------------|
| `compaction_rate_mb_s` | 100 | 10-1000 | Background compaction throughput cap (MB/s). |
| `gc_interval_s` | 300 | 60-3600 | Interval between GC scans for reclaimable chunks. |
| `rebalance_rate_mb_s` | 50 | 0-500 | Throughput of an evacuation of a device (MB/s). At 0 nothing is moved. |
| `scrub_interval_h` | 168 (7 days) | 24-720 | Interval between integrity scrub runs. |
| `max_concurrent_repairs` | 4 | 1-32 | Maximum parallel EC repair jobs. |
| `stream_proc_poll_ms` | 100 | 10-1000 | View materialization polling interval (ms). |
| `inline_threshold_bytes` | 4096 | 512-65536 | Default inline threshold for new shards. |
| `raft_snapshot_interval` | 10000 | 1000-100000 | Entries between Raft snapshots. |

### Per-pool tuning

The four percentages are **specified, not built**: they cannot be set, and nothing acts on them
([what ships](cluster-management.md#pool-capacity-thresholds)).

| Parameter | Default | Range | Description |
|-----------|---------|-------|-------------|
| `ec_data_chunks` | 4 (NVMe) / 8 (HDD) | 2-16 | EC data fragment count. Immutable per pool after creation (I-C6). |
| `ec_parity_chunks` | 2 (NVMe) / 3 (HDD) | 1-8 | EC parity fragment count. Immutable per pool after creation. |
| `replication_count` | 3 | 2-5 | For replication pools (non-EC). |
| `warning_threshold_pct` | Per device class | 50-95 | Pool capacity warning level. |
| `critical_threshold_pct` | Per device class | 60-98 | Pool capacity critical level. Writes rejected. |
| `readonly_threshold_pct` | Per device class | 70-99 | Read-only level. In-flight writes drain. |
| `target_fill_pct` | 70 (SSD) / 80 (HDD) | 50-90 | Rebalance target fill level. |

Default capacity thresholds by device class (specified):

| State | NVMe/SSD | HDD |
|-------|----------|-----|
| Healthy | 0-75% | 0-85% |
| Warning | 75-85% | 85-92% |
| Critical | 85-92% | 92-97% |
| ReadOnly | 92-97% | 97-99% |
| Full | 97-100% | 99-100% |

Every change is recorded in the cluster's audit log before it is made, with
the parameter, the old and the new value, the time and the admin (I-A6). If it
cannot be recorded it is not made.

---

## Environment variable summary

Quick reference of the variables on this page (the server reads more —
see [`durability.md`](../operations/durability.md) for the flush knobs
and [`dashboard.md`](dashboard.md) for the admin-token variables):

```bash
# Network
KISEKI_DATA_ADDR=0.0.0.0:9100
KISEKI_ADVISORY_ADDR=0.0.0.0:9101
KISEKI_S3_ADDR=0.0.0.0:9000
KISEKI_NFS_ADDR=0.0.0.0:2049
KISEKI_METRICS_ADDR=0.0.0.0:9090
KISEKI_UI_ADDR=0.0.0.0:9443
KISEKI_RAFT_ADDR=0.0.0.0:9300

# Cluster
KISEKI_NODE_ID=1
KISEKI_RAFT_PEERS=1=node1:9300,2=node2:9300,3=node3:9300
KISEKI_BOOTSTRAP=false
KISEKI_PRUNE_MEMBER_WAIT_S=86400

# Storage
KISEKI_DATA_DIR=/var/lib/kiseki

# TLS
KISEKI_CA_PATH=/etc/kiseki/tls/ca.crt
KISEKI_CERT_PATH=/etc/kiseki/tls/server.crt
KISEKI_KEY_PATH=/etc/kiseki/tls/server.key
# KISEKI_CRL_PATH is checked by some listeners only (see TLS section)

# Metadata capacity
KISEKI_META_SOFT_LIMIT_PCT=50
KISEKI_META_HARD_LIMIT_PCT=75

# Observability
OTEL_EXPORTER_OTLP_ENDPOINT=http://jaeger:4317
OTEL_SERVICE_NAME=kiseki-server
RUST_LOG=kiseki=info
```
