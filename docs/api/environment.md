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
| `KISEKI_MGMT_ADDR` | `SocketAddr` | (unset) | Cluster management gRPC listener (D38b). When set, `ControlService`, `KeyManagerService`, `AdminService` and `StorageAdminService` move off the data listener onto this address, keeping their certificate checks. Unset, they share the data listener and the node logs a warning. Must differ from `KISEKI_DATA_ADDR`. On a multi-node cluster, also set `KISEKI_MGMT_PEERS`. |
| `KISEKI_MGMT_PEERS` | `id=host:port,...` | (unset) | The other nodes' `KISEKI_MGMT_ADDR`. Read only when `KISEKI_MGMT_ADDR` is set: node-to-node admin forwarding (retention holds, split, merge) dials these. A node with `KISEKI_MGMT_ADDR` set refuses to start if any other Raft voter is missing from this list. |
| `KISEKI_METRICS_ADDR` | `SocketAddr` | `0.0.0.0:9090` | Listener address for Prometheus metrics and the JSON for operators; on a cluster without TLS also for the web page |
| `KISEKI_UI_ADDR` | `SocketAddr` | (unset) | Listener address for the web page on a cluster with TLS, which takes certificates of cluster admins and SREs only. Unset: no web page there. Without TLS it does nothing. See [`admin/dashboard.md`](../admin/dashboard.md) |
| `KISEKI_WRITE_MEMORY_MB` | `u64` | a sixth of the memory | What the node holds of files with writes that are not stored yet (NFS, native mounts). One tenant gets half, which is also the largest file it can write to. See [`admin/configuration.md`](../admin/configuration.md#memory-for-unstored-writes) |
| `KISEKI_DATA_DIR` | `PathBuf` | (none) | Persistent storage directory. Every store under it is a fjall database, and a fjall database is a **directory**, not a single file (ADR-022 rev-7 removed the last `.redb` path). If unset, runs in-memory only. See [`admin/configuration.md`](../admin/configuration.md) for the layout. |
| `KISEKI_NODE_ID` | `u64` | `0` | Raft node ID. 0 = single-node mode. |
| `KISEKI_PROFILE` | `production`\|`test`\|`dev` | `production` | Deployment profile. **It is per cluster**: the control plane records the first leader's profile, and a node whose own differs exits. Under `production` a node whose key memory cannot be locked (`mlock`, D26c-i) does not start; under `test` or `dev` it warns. Under `production` a node without TLS does not start either, also a single one (ADR-058 D3, D39a). **Under `dev` without TLS a cluster leaves the first tenant's buckets open to everybody who reaches it** ([`rights`](cli.md#rights)); with any other profile, or with TLS, a bucket is closed until its tenant's admin sets rights, for which the cluster needs TLS. Any other value refuses to start, so a typo cannot select a weaker profile. |
| `KISEKI_BOOTSTRAP` | `bool` | `false` | Create a well-known bootstrap shard on startup. Set to `true` or `1` for development/testing. |
| `KISEKI_ADVISORY_STREAM_ADDR` | `SocketAddr` | `0.0.0.0:9102` | Advisory stream listener address |
| `KISEKI_PORTMAP_ADDR` | `SocketAddr` | `0.0.0.0:111` | Minimal portmapper for NFSv3 mounts; `disabled` turns it off. A failed bind is logged, not fatal. |
| `KISEKI_DS_ADDR` | `SocketAddr` | `0.0.0.0:2052` | pNFS data-server listener address |
| `KISEKI_PNFS_ENABLED` | `bool` | `true` | pNFS layouts on/off |
| `KISEKI_MIN_ACKS` | `usize` | `2` | Durable intent copies (local included) before an S3/native write is acked (ADR-047). A floor, not the quorum: the ack also needs a strict majority of the shard's voters (I-CS1), so a value below a majority raises to it. On a 5-voter shard the default acks at 3. The first leader of a shard with at least this many voters writes the value into the shard's log (at least 2 if the shard has more than one voter); changing the variable later has no effect on that shard. With fewer voters the shard takes no S3 or native writes, and refuses deletes and reads that must see the latest write (NFS, FUSE, `x-kiseki-perspective`). A drain leaves a shard at least this many voters. |
| `KISEKI_INTENT_PULL_INTERVAL_MS` | `u64` | `5000` | How often a shard leader fetches acknowledged writes it did not receive itself from the other voters. An ack does not need the leader, so such a write stays unreadable for about this long, plus up to 10 s if a voter hangs, plus the commit itself. The settled floor (ADR-047 R3-2) moves at this pace too. `0` pulls on every supervisor tick; there is no off switch. |

---

## Security and access (development opt-outs)

| Variable | Default | Description |
|---|---|---|
| `KISEKI_ALLOW_PLAINTEXT_NFS` | `false` | With `KISEKI_INSECURE_NFS`, permits the audited plaintext NFS fallback (ADR-038 §D4.2). Without a TLS bundle and without **both** flags, the server refuses to start. With a TLS bundle configured and both flags, it also refuses to start (2026-12-22): a TLS cluster admits tenants by certificate, and plaintext NFS is single-tenant only (ADR-038 §D4.2.4). |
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

## Identity providers

The signing keys of the tenants' identity providers
([ADR-059](../decisions/adr/059-identities-and-rights-inside-a-tenant.md) D2). Without these
settings a tenant's admin enters them, with
[`kiseki-admin identity-provider sync`](cli.md#identity-provider).

| Variable | Type | Default | Description |
|---|---|---|---|
| `KISEKI_IDP_FETCH_HOSTS` | `String` | (empty) | From which hosts the cluster may fetch signing keys: `host` or `host:port`, with commas, without patterns. Port 443 if none is named. A tenant's admin says which provider it is, so permit only hosts that every tenant may have your storage nodes ask. The same on every node. |
| `KISEKI_KMS_HOSTS` | `String` | (empty) | Which key providers the nodes may ask for the keys of tenants that [have one of their own](../admin/key-management.md#external-kms-providers-adr-028): `host` or `host:port`, with commas, without patterns. Port 443 if none is named. Empty: no tenant can have one. The same on every node. |
| `KISEKI_IDP_FETCH_CA` | `PathBuf` | (none) | PEM file with authorities that these hosts' certificates may be of, beside the public ones. |

The node that leads the control plane fetches, every hour and when a token has an unknown key,
at most once a minute for a tenant. It uses HTTPS only, follows no redirect and reads at most
64 KiB. `HTTPS_PROXY` is honoured. A server does not start with a list or a file that it cannot
read.

---

## System master key (GH #109, ADR-007)

A storage node has no master key of its own. It fetches the current
system master key from the `kiseki-keyserver` group over mTLS,
presenting a certificate with the `spiffe://cluster/fabric/<id>` URI SAN
(`<id>` is the node's FQDN, as its `KISEKI_RAFT_PEERS` entry spells it),
and accepts it only from a server whose certificate carries
`spiffe://cluster/keyserver/<id>`. The key is held in memory only.

Without a key the node **fails closed**: it keeps waiting for
`KISEKI_MASTER_KEY_BOOT_WAIT_SECS`, then comes up **not ready**:
`/health` answers 503, and every read and write is refused with a
retriable error (S3: 503 + `Retry-After`). It keeps trying in the
background and serves once the key arrives.

| Variable | Type | Default | Description |
|---|---|---|---|
| `KISEKI_KEYSERVER_ADDRS` | `host:port,…` | (none) | The keyservers' `KeyManagerService` addresses (port 9400). Unset: the node never gets a key and refuses all data. |
| `KISEKI_TENANT_KEY_TTL_SECS` | seconds | `60` | How long a node caches a tenant's KEK and root (I-K15, clamped to 5-300). A crypto-shred takes effect on the node within it; past it, no keyserver means no access to that tenant. |
| `KISEKI_KEYSERVER_CA_PATH` | `PathBuf` | `KISEKI_CA_PATH` | CA for the keyserver connection |
| `KISEKI_KEYSERVER_CERT_PATH` | `PathBuf` | `KISEKI_CERT_PATH` | Client certificate; must carry the `fabric` role, and the same `fabric/<id>` as the node's own certificate: else no system key can be destroyed. Set all three `KISEKI_KEYSERVER_*_PATH` or none. |
| `KISEKI_KEYSERVER_KEY_PATH` | `PathBuf` | `KISEKI_KEY_PATH` | Client private key |
| `KISEKI_MASTER_KEY_BOOT_WAIT_SECS` | `u64` | `45` | How long boot waits for the key before coming up not ready |
| `KISEKI_MASTER_KEY_POLL_SECS` | `u64` | `30` | How often a node asks the keyserver for its master key epochs (1 to 300). A rotation takes effect on the node within it (#358). A keyserver takes a node for gone that has not asked for an hour, so a longer time is cut to 300 s |
| `KISEKI_DEV_INSECURE_MASTER_KEY` | `1` | (unset) | **Development only.** With no keyserver configured, seal everything under a fixed, public key, logged at error level on every boot. Anyone can decrypt the data. Refused under `KISEKI_PROFILE=production`, which is the default (D26c-iii). |

### `kiseki-keyserver`

| Variable | Type | Default | Description |
|---|---|---|---|
| `KISEKI_KEYSERVER_NODE_ID` | `u64` | (required) | Non-zero member id |
| `KISEKI_KEYSERVER_PEERS` | `id=host:port,…` | (none = single member) | Key-group Raft addresses (port 9401), this member included. No two members may have the same address |
| `KISEKI_KEYSERVER_GRPC_ADDR` | `SocketAddr` | `0.0.0.0:9400` | `KeyManagerService` listener |
| `KISEKI_DATA_DIR` | `PathBuf` | (required) | Key-group Raft log (sealed at rest) |
| `KISEKI_CA_PATH`, `KISEKI_CERT_PATH`, `KISEKI_KEY_PATH` | `PathBuf` | (required) | The keyserver's own certificate must carry the `keyserver` role |
| `KISEKI_CRL_PATH` | `PathBuf` | (none) | Optional CRL |
| `KISEKI_PROFILE` | `production`\|`test`\|`dev` | `production` | Under `production` the keyserver does not start if key memory cannot be locked (D26c-i) or if `KISEKI_KEYSERVER_SHRED_WINDOW_SECS` is below 24 h (D26a-iv). The key group records its first leader's profile; a member whose own differs does not start, and `CurrentEpoch` reports the group's profile so a storage node of another profile exits (D26c-ii). |
| `KISEKI_KEYSERVER_AUDIT_ADDRS` | `host:port,…` | (none) | Management addresses of the storage cluster's voting nodes, where key rotations and shreds are recorded before they run (I-A7). **Required under `production`**; without it a `test` or `dev` keyserver writes those records to its process log only. |
| `KISEKI_KEYSERVER_AUDIT_CA_PATH`, `KISEKI_KEYSERVER_AUDIT_CERT_PATH`, `KISEKI_KEYSERVER_AUDIT_KEY_PATH` | `PathBuf` | the keyserver's own | TLS material for those connections when the storage cluster has another CA. Set all three or none. The certificate must carry the `keyserver` role. |
| `KISEKI_KEYSERVER_SHRED_WINDOW_SECS` | seconds | `86400` | The break-glass shred objection window (D26a). Below 24 h only under `test` or `dev`. |
| `KISEKI_KEYSERVER_RETIRED_KEEP_DAYS` | days | `7` | How long the storage nodes must have nothing under a retired system key before the key counts as unused (ADR-003 Rev 3). At least 3 under `production`. |

---

## Raft configuration

| Variable | Type | Default | Description |
|---|---|---|---|
| `KISEKI_RAFT_ADDR` | `SocketAddr` | (none) | Raft RPC listen address. Required for multi-node clusters. |
| `KISEKI_RAFT_PEERS` | `String` | (empty) | Comma-separated peer list in `id=addr` format, e.g. `1=node1.kiseki.example:9200,2=node2.kiseki.example:9200,3=node3.kiseki.example:9200`. No two nodes may have the same address: the node does not start then. Under the production profile voters must be listed by FQDN (D32a); see `docs/admin/configuration.md`. |

---

## Metadata capacity (ADR-030)

| Variable | Type | Default | Description |
|---|---|---|---|
| `KISEKI_META_SOFT_LIMIT_PCT` | `u8` | `50` | Soft limit percentage for system disk metadata usage. Exceeding triggers inline threshold reduction. |
| `KISEKI_META_HARD_LIMIT_PCT` | `u8` | `75` | Hard limit percentage for system disk metadata usage. Exceeding forces inline threshold to INLINE_FLOOR and emits alert (I-SF2). |
| `KISEKI_RAFT_INLINE_MBPS` | `u32` | `10` | Per-shard Raft inline throughput cap in MB/s. Prevents inline data from starving metadata-only Raft operations (I-SF7). |
| `KISEKI_INLINE_THRESHOLD_RECOMPUTE_S` | `u64` | `60` | How often a shard's leader asks how full the members' system disks are (I-SF1, I-SF2), in seconds. With `0` nothing is decided, and after a restart the node keeps objects of up to 4096 bytes in the log, whatever the disks and the write rate say. Set it alike on all nodes. |
| `KISEKI_METRICS_PORT` | `u16` | port of `KISEKI_METRICS_ADDR` | Where the other nodes serve their metrics, if not at the same port as this one. Each node asks them there how they are, for the web page and `kiseki-admin status`, and the leaders how full their system disks are. |

---

## Mount

`kiseki-client mount` reads the three files with the names that a storage node uses
(`KISEKI_CA_PATH`, `KISEKI_CERT_PATH`, `KISEKI_KEY_PATH`), and:

| Variable | Type | Default | Description |
|---|---|---|---|
| `KISEKI_TOKEN_FILE` | `PathBuf` | (none) | A file with a token of the tenant's identity provider: as whom the mount acts (as `--token-file`; [FUSE Mount](../guide/fuse-mount.md#who-the-mount-is)). Needs TLS. |

---

## Client cache configuration

A mount takes its cache from options (see [Client Cache](../guide/client-cache.md)), and the Python
bindings read no environment variables.

| Variable | Type | Default | Description |
|---|---|---|---|
| `KISEKI_CACHE_POOL_ID` | string | none | The pool that `kiseki-client stage` has for this `kiseki-client mount` |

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
| `KISEKI_CHUNK_FLUSH_INTERVAL_MS` | `u64` | `100` | Block-device fsync cadence. Lower = smaller loss window, more device sync overhead. 0 counts as 1. |

On the server, these windows are drained early by `gateway.fsync_pending()`.
An NFS COMMIT, and an NFS WRITE that asks to be stable, call it before they
answer. So does the native `GatewayDataService` `Fsync` handler, but no shipped
client sends that request: the remote FUSE mount's `fsync_pending()` is the no-op
trait default. A `fsync(2)` on a FUSE mount does not shorten the loss window. See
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
# No keyserver: development-only fixed key (see "System master key").
export KISEKI_DEV_INSECURE_MASTER_KEY=1
export KISEKI_PROFILE=dev   # the dev key is refused under production (the default)
kiseki-server
```

## Example: three-node cluster

```bash
# Node 1
export KISEKI_NODE_ID=1
export KISEKI_DATA_DIR=/var/lib/kiseki
export KISEKI_RAFT_ADDR=10.0.0.1:9200
# Voters by FQDN (D32a); an IP is refused under the production profile.
export KISEKI_RAFT_PEERS=1=node1.kiseki.example:9200,2=node2.kiseki.example:9200,3=node3.kiseki.example:9200
export KISEKI_CA_PATH=/etc/kiseki/ca.pem
export KISEKI_CERT_PATH=/etc/kiseki/node1.pem
export KISEKI_KEY_PATH=/etc/kiseki/node1-key.pem
# node1.pem carries spiffe://cluster/fabric/node1.kiseki.example: the
# fabric id is this node's host as KISEKI_RAFT_PEERS lists it. It also
# authenticates to the keyservers.
export KISEKI_KEYSERVER_ADDRS=10.0.0.11:9400,10.0.0.12:9400,10.0.0.13:9400
export KISEKI_BOOTSTRAP=true
kiseki-server
```
