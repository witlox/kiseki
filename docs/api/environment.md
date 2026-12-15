# Environment Variables

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

`kiseki-server` is configured with environment variables only; it reads
no configuration file (I-K8: keys are never stored in configuration
files). This page covers the main variables. The code reads more than
100 `KISEKI_*` variables in total; `grep -rhoE '"KISEKI_[A-Z0-9_]+"' crates`
lists them all.

---

## Server configuration

| Variable | Type | Default | Description |
|---|---|---|---|
| `KISEKI_DATA_ADDR` | `SocketAddr` | `0.0.0.0:9100` | Data-path gRPC listener address |
| `KISEKI_ADVISORY_ADDR` | `SocketAddr` | `0.0.0.0:9101` | Advisory gRPC listener address (isolated runtime) |
| `KISEKI_S3_ADDR` | `SocketAddr` | `0.0.0.0:9000` | S3 HTTP gateway listener address |
| `KISEKI_NFS_ADDR` | `SocketAddr` | `0.0.0.0:2049` | NFS server listener address |
| `KISEKI_METRICS_ADDR` | `SocketAddr` | `0.0.0.0:9090` | Prometheus metrics and admin UI listener address |
| `KISEKI_DATA_DIR` | `PathBuf` | (none) | Persistent storage directory. Every store under it is a fjall database, and a fjall database is a **directory**, not a single file (ADR-022 rev-7 removed the last `.redb` path). If unset, runs in-memory only. See [`admin/configuration.md`](../admin/configuration.md) for the layout. |
| `KISEKI_NODE_ID` | `u64` | `0` | Raft node ID. 0 = single-node mode. |
| `KISEKI_BOOTSTRAP` | `bool` | `false` | Create a well-known bootstrap shard on startup. Set to `true` or `1` for development/testing. |
| `KISEKI_ADVISORY_STREAM_ADDR` | `SocketAddr` | `0.0.0.0:9102` | Advisory stream listener address |
| `KISEKI_PORTMAP_ADDR` | `SocketAddr` | `0.0.0.0:111` | Minimal portmapper for NFSv3 mounts; `disabled` turns it off. A failed bind is logged, not fatal. |
| `KISEKI_DS_ADDR` | `SocketAddr` | `0.0.0.0:2052` | pNFS data-server listener address |
| `KISEKI_PNFS_ENABLED` | `bool` | `true` | pNFS layouts on/off |

---

## Security and access (development opt-outs)

| Variable | Default | Description |
|---|---|---|
| `KISEKI_ALLOW_PLAINTEXT_NFS` | `false` | With `KISEKI_INSECURE_NFS`, permits the audited plaintext NFS fallback (ADR-038 §D4.2). Without a TLS bundle and without **both** flags, the server refuses to start. |
| `KISEKI_INSECURE_NFS` | `false` | Second required flag for plaintext NFS (`true` or `1`). |
| `KISEKI_ADMIN_TOKEN` | (unset) | Bearer token for the admin HTTP tier (`/admin/*`, `/ui/*`). |
| `KISEKI_ADMIN_AUTH_DISABLED` | `false` | `true` disables admin-tier auth. If neither this nor `KISEKI_ADMIN_TOKEN` is set, admin routes return a misconfiguration error. |
| `KISEKI_CLIENT_TOKEN` | (unset) | Non-admin Bearer token accepted on `/cluster/info`. |
| `KISEKI_CLUSTER_INFO_PUBLIC` | `false` | `true` makes `/cluster/info` unauthenticated. |

See [REST API](rest.md#authentication-tiers). The S3 gateway has no
authentication setting: it does not authenticate at all (see
[S3 API](../guide/s3-api.md#authentication)).

---

## TLS configuration

TLS is enabled when all three path variables are set. Without them, the
S3 and gRPC listeners serve plaintext, and the NFS listener **refuses to
start** unless both `KISEKI_ALLOW_PLAINTEXT_NFS=true` and
`KISEKI_INSECURE_NFS=true` are set (see above).

| Variable | Type | Default | Description |
|---|---|---|---|
| `KISEKI_CA_PATH` | `PathBuf` | (none) | Cluster CA certificate PEM file |
| `KISEKI_CERT_PATH` | `PathBuf` | (none) | Node certificate chain PEM file |
| `KISEKI_KEY_PATH` | `PathBuf` | (none) | Node private key PEM file |
| `KISEKI_CRL_PATH` | `PathBuf` | (none) | Optional CRL PEM file for certificate revocation |

---

## Raft configuration

| Variable | Type | Default | Description |
|---|---|---|---|
| `KISEKI_RAFT_ADDR` | `SocketAddr` | (none) | Raft RPC listen address. Required for multi-node clusters. |
| `KISEKI_RAFT_PEERS` | `String` | (empty) | Comma-separated peer list in `id=addr` format, e.g. `1=10.0.0.1:9200,2=10.0.0.2:9200,3=10.0.0.3:9200` |

---

## Metadata capacity (ADR-030)

| Variable | Type | Default | Description |
|---|---|---|---|
| `KISEKI_META_SOFT_LIMIT_PCT` | `u8` | `50` | Soft limit percentage for system disk metadata usage. Exceeding triggers inline threshold reduction. |
| `KISEKI_META_HARD_LIMIT_PCT` | `u8` | `75` | Hard limit percentage for system disk metadata usage. Exceeding forces inline threshold to INLINE_FLOOR and emits alert (I-SF2). |
| `KISEKI_RAFT_INLINE_MBPS` | `u32` | `10` | Per-shard Raft inline throughput cap in MB/s. Prevents inline data from starving metadata-only Raft operations (I-SF7). |

---

## Client cache configuration

Read by the `kiseki-client` CLI's `stage` and `cache` subcommands only.
The FUSE mount does not use the cache, and the Python bindings read no
environment variables (see [Client Cache & Staging](../guide/client-cache.md)).

| Variable | Type | Default | Description |
|---|---|---|---|
| `KISEKI_CACHE_MODE` | `String` | `organic` | `organic`, `pinned` or `bypass`; anything else → `organic` |
| `KISEKI_CACHE_DIR` | `PathBuf` | `/tmp/kiseki-cache` | Cache pool directory |
| `KISEKI_CACHE_L1_MAX` | `u64` | 268435456 (256 MiB) | L1 size in bytes |
| `KISEKI_CACHE_L2_MAX` | `u64` | 53687091200 (50 GiB) | L2 size in bytes |

`KISEKI_CACHE_POOL_ID` (staging handoff) is specified in ADR-031 but not
built.

---

## Transport configuration

| Variable | Type | Default | Description |
|---|---|---|---|
| `KISEKI_NATIVE_TRANSPORT` | `String` | `auto` | Server-side native binding pin: `grpc`, `tcp`, `ibverbs`, `libfabric` or `auto` |
| `KISEKI_NATIVE_IBVERBS_DEV` | `String` | (unset) | InfiniBand device for the ibverbs binding probe |
| `KISEKI_NATIVE_IBVERBS_PORT` | `u8` | `1` | InfiniBand port for the ibverbs binding probe |

---

## Observability

Standard Rust/tokio observability variables:

| Variable | Type | Default | Description |
|---|---|---|---|
| `RUST_LOG` | `String` | `info` | Log filter directive (e.g., `kiseki_log=debug,kiseki_raft=trace`) |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | `String` | (none) | OpenTelemetry collector endpoint for distributed tracing |
| `KISEKI_OBSERVABILITY` | `String` | `on` | Set to `off` to bypass `InstrumentedLogOps` / `InstrumentedKeyManager` wrappers for hot-path latency-sensitive deployments. Disables fine-grained per-op metrics; coarse counters and traces still emitted. |

---

## Durability tuning (read [`operations/durability.md`](../operations/durability.md) before changing)

Group-commit knobs trade per-op fsync stalls for a bounded loss window
on hard reset. Safe at the targeted 10–100+ node deployment shapes
where R-3/EC-4+2 replicas + scrub recover per-node loss windows.

| Variable | Type | Default | Description |
|---|---|---|---|
| `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS` | `u64` | (unset = per-write fsync) | When set, composition-store writes commit with fjall `PersistMode::Buffer` and a background task drives a `SyncAll` barrier every N ms. See the note below on what `fsync(2)` does and does not drain. |
| `KISEKI_CHUNK_FLUSH_INTERVAL_MS` | `u64` | `100` | Block-device fsync cadence. Lower = smaller loss window, more device sync overhead. |

On the server, these windows are drained early by `gateway.fsync_pending()`.
In the shipped code, only the native `GatewayDataService` `Fsync` handler
calls it. The shipped clients do not trigger it:

- the remote FUSE mount's `fsync_pending()` is the no-op trait default and
  never sends `Fsync`;
- the NFS gateway does not call it (NFSv4 COMMIT is a no-op; NFSv3 COMMIT
  only flushes the gateway's write buffer).

So a client `fsync(2)` does not shorten the loss window. See
[FUSE Mount](../guide/fuse-mount.md) and [NFS Access](../guide/nfs-access.md).

---

## Example: single-node development

```bash
export KISEKI_DATA_DIR=/var/lib/kiseki
export KISEKI_BOOTSTRAP=true
# No TLS bundle: NFS refuses to start without both plaintext opt-ins.
export KISEKI_ALLOW_PLAINTEXT_NFS=true
export KISEKI_INSECURE_NFS=true
# Admin tier: set a token, or opt out for local development.
export KISEKI_ADMIN_AUTH_DISABLED=true
kiseki-server
```

## Example: three-node cluster

```bash
# Node 1
export KISEKI_NODE_ID=1
export KISEKI_DATA_DIR=/var/lib/kiseki
export KISEKI_RAFT_ADDR=10.0.0.1:9200
export KISEKI_RAFT_PEERS=1=10.0.0.1:9200,2=10.0.0.2:9200,3=10.0.0.3:9200
export KISEKI_CA_PATH=/etc/kiseki/ca.pem
export KISEKI_CERT_PATH=/etc/kiseki/node1.pem
export KISEKI_KEY_PATH=/etc/kiseki/node1-key.pem
export KISEKI_BOOTSTRAP=true
kiseki-server
```
