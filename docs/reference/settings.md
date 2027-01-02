# Settings

All programs take their settings from environment variables. There is no configuration file. This page has every variable that a
shipped program reads; examples of complete files are in [`examples/`](https://github.com/witlox/kiseki/tree/main/examples). What a
running node has is shown by [`kiseki-admin config show`](cli.md).

- A program reads them **once, at the start**.
- Settings belong to one node. Where all nodes need the same value the table says so; nothing checks it, unless the table says "refuses".
- An address to listen on is an IP address and a port, `0.0.0.0:9100`, no host name. With one that cannot be read the program does not start.
- **A number that cannot be read counts as not set**, without a word, unless the table says "refuses".
- "Refuses" means that the program does not start.

## kiseki-server

### What every cluster sets

| Variable | Default | What |
|---|---|---|
| `KISEKI_PROFILE` | `production` | `production`, `test` or `dev`; refuses anything else. One for the whole cluster, keyservers included: the first start records it, and a node with another one refuses. [What production refuses](#what-the-production-profile-refuses) |
| `KISEKI_NODE_ID` | `0` | The number of this node, 1 or more, and never another one later. **With 0 the node starts as a cluster of its own.** Refuses what is no number |
| `KISEKI_RAFT_PEERS` | empty | All storage nodes, this one too: `1=node1.example.com:9300,2=…`. The same on all nodes. With one entry or none the node is a cluster of its own. Refuses an entry without `=`, an id that is no number, an id or address that is there twice, and a host that is no name and no IPv4 address |
| `KISEKI_BOOTSTRAP` | `false` | `true` or `1` on exactly one node. It makes the first shard when all other nodes have answered that they do not have it. It can stay set |
| `KISEKI_KEYSERVER_ADDRS` | none | `host:port,…` of all keyservers (port 9400). Without it the node never gets a key, answers 503 at `/health`, and refuses all reads and writes |
| `KISEKI_DATA_DIR` | **none: everything in memory, and lost at the end** | [The data directory](#the-data-directory) |
| `KISEKI_CA_PATH`, `KISEKI_CERT_PATH`, `KISEKI_KEY_PATH` | none | PEM files: the cluster's CA, this node's [certificate](../install/certificates.md) and its key. TLS is on if all three are set. Refuses files that cannot be read |
| `KISEKI_CRL_PATH` | none | PEM file with [revoked certificates](../install/certificates.md#revoke-a-certificate), for all listeners that have TLS |
| `KISEKI_ADMIN_TOKEN` | none | Opens `/admin` and the web pages ([REST](rest.md#who-may-ask)). The same on all nodes |

### Listeners

| Variable | Default | What |
|---|---|---|
| `KISEKI_DATA_ADDR` | `0.0.0.0:9100` | gRPC for data, and for administration if that has no address of its own. **The port plus 50 is taken as well**, on all addresses, for pieces of files between nodes |
| `KISEKI_MGMT_ADDR` | none | gRPC for [administration alone](../install/storage-nodes.md#a-network-of-its-own-for-administration). Refuses the address of `KISEKI_DATA_ADDR`. Without it the node warns |
| `KISEKI_S3_ADDR` | `0.0.0.0:9000` | S3 |
| `KISEKI_NFS_ADDR` | `0.0.0.0:2049` | NFS |
| `KISEKI_DS_ADDR` | `0.0.0.0:2052` | NFS, for direct reads (pNFS) |
| `KISEKI_PORTMAP_ADDR` | `0.0.0.0:111` | For NFSv3 clients that ask for ports. `disabled` turns it off. Without the right to use a port below 1024 it is off, with an error in the log |
| `KISEKI_NATIVE_TCP_ADDR` | `0.0.0.0:9103` | The native protocol, which mounts use. `disabled` turns it off |
| `KISEKI_ADVISORY_ADDR` | `0.0.0.0:9101` | Workflow hints over gRPC |
| `KISEKI_ADVISORY_STREAM_ADDR` | `0.0.0.0:9102` | Workflow hints over a stream |
| `KISEKI_METRICS_ADDR` | `0.0.0.0:9090` | `/metrics`, `/health` and `/admin`, and without TLS the web page. Plain HTTP |
| `KISEKI_UI_ADDR` | – | The [web page](../operate/dashboard.md) on a cluster with TLS, for certificates of administrators, such as `0.0.0.0:9443`. The same port on every node. Without it there is none |
| `KISEKI_RAFT_ADDR` | `0.0.0.0:9300` | Raft between the nodes |

### Addresses of the other nodes

Each is a list `id=host:port,…`. Without it the node takes the hosts of `KISEKI_RAFT_PEERS` and its own port for the service.

| Variable | For |
|---|---|
| `KISEKI_MGMT_PEERS` | administration. Needed with `KISEKI_MGMT_ADDR`: refuses if another node is missing in it |
| `KISEKI_PEER_DATA_ADDRS` | the gRPC data port that clients are sent to |
| `KISEKI_FABRIC_PEERS` | pieces of files |
| `KISEKI_DS_PEERS` | direct reads over NFS |

| Variable | Default | What |
|---|---|---|
| `KISEKI_METRICS_PORT` | the port of `KISEKI_METRICS_ADDR` | Where the other nodes serve `/metrics`, if not at the same port. Each node asks there how they are, and a shard's leader how full the disks are |
| `KISEKI_NATIVE_GRPC_ADDR` | none | Leave it unset. It changes what clients are told, and not where the node listens |

### Disks

| Variable | Default | What |
|---|---|---|
| `KISEKI_RAW_DEVICES` | none | Whole disks for the data of files, with commas. Use names from `/dev/disk/by-id`. The order does not matter. Refuses a disk that [something else uses](../install/storage-nodes.md#2-the-disks) |
| `KISEKI_CHUNK_DEVICE_BYTES` | 4 GiB | Size of the file `chunks/data.dev`, which takes the place of disks if `KISEKI_RAW_DEVICES` is not set. In bytes, and only when the file is made |
| `KISEKI_DEVICE_TAGS` | none | Where metadata and small files go: `/mount=tag,…`, with the tags `fast-meta` and `fast-small`, one for each mount. [More](../operate/disks.md#where-metadata-and-small-files-are) |
| `KISEKI_SYSTEM_DISK_KIND` | what the kernel says | `fast` or `slow`: whether the disk of the data directory rotates. Virtual disks often say so wrongly. Refuses anything else. It matters for [votes that leave slow disks](../operate/shards.md#votes-that-leave-slow-disks) |
| `KISEKI_TMP_DIR` | the system's | An absolute path for temporary files. Only a node without a data directory needs it |
| `KISEKI_META_SOFT_LIMIT_PCT` | `50` | From this percentage on of the data directory's file system hardly any small files are stored beside the names |
| `KISEKI_META_HARD_LIMIT_PCT` | `75` | The same, and the shard's leader logs an error |
| `KISEKI_CAPACITY_REFRESH_INTERVAL_S` | `30` | Seconds between two looks at how full it is |

### Access over HTTP, and development

| Variable | Default | What |
|---|---|---|
| `KISEKI_CLIENT_TOKEN` | none | Opens `/cluster/info` only |
| `KISEKI_CLUSTER_INFO_PUBLIC` | `false` | `true`: `/cluster/info` without a token |
| `KISEKI_ADMIN_AUTH_DISABLED` | `false` | `true`: `/admin` and the web pages without a token. **Development only**: refused under production |
| `KISEKI_AUDIT_CROSS_TENANT_READ` | `false` | `true`, `1` or `yes`: whoever has the admin token can read the audit records of all tenants. Recorded in the audit log at every start |
| `KISEKI_ALLOW_PLAINTEXT_NFS`, `KISEKI_INSECURE_NFS` | `false` | Both `true`: NFS without TLS, for everybody. Needed to start without certificates, and refused with them. **Development only** |
| `KISEKI_DEV_INSECURE_MASTER_KEY` | none | `1`, and no keyserver: seals everything with a key that is in the source code. **Development only** |

### Keys

| Variable | Default | What |
|---|---|---|
| `KISEKI_KEYSERVER_CA_PATH`, `KISEKI_KEYSERVER_CERT_PATH`, `KISEKI_KEYSERVER_KEY_PATH` | the node's own | For the connection to the keyservers, if these have another CA. All three or none. The certificate has the same `spiffe://cluster/fabric/<host>` as the node's own |
| `KISEKI_MASTER_KEY_BOOT_WAIT_SECS` | `45` | How long the start waits for the key. Then the node comes up with 503, and goes on asking |
| `KISEKI_MASTER_KEY_POLL_SECS` | `30` | 1 to 300. How often it asks for new keys, so how long a rotation takes to arrive |
| `KISEKI_TENANT_KEY_TTL_SECS` | `60` | 5 to 300; at least 15 for a tenant with its own key. How long a node goes on with a tenant's key without asking: after that time a destroyed key is gone everywhere. The same on all nodes |
| `KISEKI_MASTER_KEY_ROTATION_GRACE_MS` | `300000` | How long tokens of the native protocol stay valid that were signed before a rotation |
| `KISEKI_KMS_HOSTS` | none | Which key providers the nodes may ask for [tenants' own keys](../secure/tenants-own-key.md): `host` or `host:port`, with commas; port 443 if there is none. The same on all nodes. Refuses a list that it cannot read |
| `KISEKI_SPIFFE_SOCKET` | none | The name misleads: it is the path of a **file** with a private key. The node makes of it the key that seals `keys/` in the data directory, instead of `KISEKI_KEY_PATH`. It does not replace the certificate |

### Identity providers

| Variable | Default | What |
|---|---|---|
| `KISEKI_IDP_FETCH_HOSTS` | none | From which hosts the cluster may fetch the signing keys of [tenants' identity providers](../secure/identities-and-rights.md): `host` or `host:port`, with commas, no patterns; port 443 if there is none. A tenant's administrator chooses among them, so name only hosts that every tenant may have your nodes ask. The same on all nodes. Refuses a list that it cannot read |
| `KISEKI_IDP_FETCH_CA` | none | PEM file with more authorities for these hosts, beside the public ones |
| `HTTPS_PROXY` | none | Proxy for these requests |

The node that leads the control plane fetches every hour, and when a token has an unknown key, at most once a minute for a tenant. It uses HTTPS only,
follows no redirect, and reads 64 KiB at most. Without these settings a tenant's administrator brings the keys, with
[`identity-provider sync`](cli.md#identity-provider).

### Memory for unstored writes

| Variable | Default | What |
|---|---|---|
| `KISEKI_WRITE_MEMORY_MB` | a sixth of the memory | What the node holds of files that clients write over NFS or a mount and that are not stored yet. One tenant gets at most half |

- **Half of it is also the largest file** that can be written to that way, **and 4 GiB less one byte is the most**, whatever
  the value. A longer one is refused (`EFBIG`). S3 uploads in parts have no such limit.
- Give it more than the files to which one tenant writes at the same time on this node. Otherwise they take turns, and at each turn a whole
  file is stored and read again.
- While a file is stored it takes up to twice its size on top. At the worst the node uses three to four times the value: with the default,
  half to two thirds of the memory.
- "The memory" is the smallest of the machine's and of the limits of the service's control groups.
- When there is no room a write waits for up to 0.5 s and is then told to ask again.

### Durability and freeing space

Read [Durability](../operate/durability.md) first: the first five decide how much a power loss can cost.

| Variable | Default | What |
|---|---|---|
| `KISEKI_CHUNK_FLUSH_INTERVAL_MS` | `100` | How often the data disks are synced. `0` counts as 1 |
| `KISEKI_SMALL_OBJECT_FLUSH_INTERVAL_MS` | `100` | The same for small files. `0`: at each write |
| `KISEKI_INTENT_FLUSH_INTERVAL_MS` | `100` | The same for the records of confirmed writes, in a cluster. `0`: at each write |
| `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS` | none: at each write | The same for names and metadata. `0` counts as 1 |
| `KISEKI_RAFT_FLUSH_INTERVAL_MS` | none: at each write | The same for the log of a single node. Without effect in a cluster |
| `KISEKI_RAFT_FSYNC_WINDOW_US`, `KISEKI_RAFT_FSYNC_BATCH` | none: off | In a cluster: gather entries of a shard's log for so many microseconds, or so many entries, before a sync. Works only if both are above 0 |
| `KISEKI_MIN_ACKS` | `2` | On how many nodes a write is before it is confirmed, never less than a majority of the shard's voters. 1 or more. A new shard takes it from its first leader; later changes do not reach it |
| `KISEKI_CHUNK_HASH` | `blake3`; in a [FIPS build](../secure/model.md#fips) `sha256`, and nothing else | `blake3` or `sha256`: what the name of a chunk is made with. The same on all nodes, and never changed on a cluster with data: a node keeps it on record in `chunk-names` in its data directory, and does not start with another |
| `KISEKI_CHUNK_RECLAIM_GRACE_S` | `300` | At least 60; the node warns below 120. Seconds from the deletion of data until its space is free. The same on all nodes |
| `KISEKI_CHUNK_GC_INTERVAL_S` | `60` | Seconds between two rounds that free space |
| `KISEKI_SMALL_GC_INTERVAL_S` | `3600` | The same for small files |
| `KISEKI_REPLACED_KEEP_S` | the grace period, which is also the least | How long what was replaced by a write or a rename can be [brought back](cli.md#unnamed) |
| `KISEKI_ORPHAN_TTL_S` | `86400` | After how long content goes that no object ever had. The same on all nodes |
| `KISEKI_UPLOAD_IDLE_S` | `604800` | After how long without a new part an unfinished S3 upload is given up. The same on all nodes |
| `KISEKI_SLAB_REWRITE_RATIO` | `0.5` | 0 to 1: how much of a collected block has to be unused before it is written anew |

### Shards

| Variable | Default | What |
|---|---|---|
| `KISEKI_SHARDS_BY_ITSELF` | none | `off`: this node begins no [split or merge](../operate/shards.md) by itself, and no vote moves to or from it. For the whole cluster use `kiseki-admin shards by-itself off` |
| `KISEKI_DRAIN_TIMEOUT_SECS` | `1800` | A [drain](../operate/nodes.md#take-a-node-out) that moves nothing for so long is given up |
| `KISEKI_PRUNE_MEMBER_WAIT_S` | `86400` | How long a shard keeps its log for a node that is away. After that the node takes the shard's records from another one when it comes back, which is more to transfer. `0`: for ever, and the logs grow until then. Set it well above the time of a restart, the same on all nodes |
| `KISEKI_MEMBER_BEHIND_DELTAS` | `100000` | If a node that answers lacks more entries than this, the shard's leader warns once a minute |
| `KISEKI_INLINE_THRESHOLD_RECOMPUTE_S` | `60` | How often a leader decides up to which size a file is small. `0`: nothing is decided. The same on all nodes |
| `KISEKI_RAFT_INLINE_MBPS` | `10` | If small files bring more than so many MB a second into a shard's log, they go to the data disks for a while |

### Transport

| Variable | Default | What |
|---|---|---|
| `KISEKI_NATIVE_TRANSPORT` | `auto` | Which of the native protocol's forms the node offers: `auto`, `grpc` or `tcp`. Refuses anything else, `ibverbs` and `libfabric` too: RDMA is not in the shipped server |
| `KISEKI_FABRIC_TRANSPORT` | `tcp` | `tcp` or `grpc`: how pieces of files go between nodes |
| `KISEKI_PNFS_ENABLED` | `true` | Direct reads over NFS |
| `KISEKI_DISABLE_PNFS_LAYOUT` | none | Anything but `0`: clients are told that there is no direct way, and read through the node that they mounted |
| `KISEKI_PNFS_STRIPE_BYTES` | 1 MiB | Size of a stripe, in bytes |
| `KISEKI_PNFS_LAYOUT_TTL_SECONDS` | `300` | How long a client may use what it was told |

### Sealed link

For clients that [decrypt what they read](cli.md#client-keys). The keys come over TLS, and the sealed content over a connection without TLS, for networks
whose cards have none ([ADR-056](../decisions/adr/056-sealed-link.md)). **Tested over TCP, and never run on CXI.** Without such a card there is little to gain. Refuses a value that it does not understand.

| Variable | Default | What |
|---|---|---|
| `KISEKI_NATIVE_SEALED_ADDR` | none: no sealed link | Where the node listens. Refuses without TLS |
| `KISEKI_NATIVE_SEALED_ADVERTISE` | the same | What clients are told. Needed if the first is `0.0.0.0`, `[::]` or has port 0 |
| `KISEKI_NATIVE_SEALED_ROOM_BYTES` | 1 GiB | How much sealed content the node keeps in memory until it is sent, at least 256 MiB. An answer has up to 64 MiB. One tenant gets up to half of it, and one user of it up to a third if nobody else has any |
| `KISEKI_NATIVE_SEALED_LINKS_PER_SOURCE` | `32` | Open links of a source |
| `KISEKI_NATIVE_CXI_ATTEST_RATE_PER_SOURCE` | `100` | New links of a source in any 60 s |
| `KISEKI_NATIVE_CXI_ATTEST_FAIL_THRESHOLD` | `10` | After so many failures one after another a source has to wait |
| `KISEKI_NATIVE_CXI_ATTEST_COOLDOWN_MS` | `60000` | For so long |
| `KISEKI_NATIVE_CXI_VERIFY_WORKERS` | `16` | Checks of certificates at once |
| `KISEKI_NATIVE_CXI_VERIFY_QUEUE_DEPTH` | `64` | Checks that may wait |

- A source is a host and a tenant together. Where many programs of one tenant read at once on one host, raise the limits for links.
- Programs that share a certificate and show no token count as one user, wherever they run. A large job needs more room, or a token for each program.
  Without room a client asks again every second, and gives up after a minute.
- Clients need a certificate with an ECDSA key on P-256.
- Who listens on the link sees when and how much a tenant reads, how long each piece is, which pieces are equal, and the client's certificate.
  What they record can be opened with the keys of its chunks, also after the tenant's key was destroyed.

### Logs, traces, metrics

| Variable | Default | What |
|---|---|---|
| `RUST_LOG` | `info` | What is logged: `warn`, or by module, `info,kiseki_raft=debug`. Logs are plain text on the standard output; there is no JSON |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | none: no traces | Collector for traces (OTLP over gRPC), `http://collector:4317` |
| `OTEL_SERVICE_NAME` | `kiseki-server` | The name in the traces |
| `OTEL_TRACES_SAMPLER_ARG` | `1.0` | Which part of the requests is traced. `0`: none |
| `KISEKI_OBSERVABILITY` | on | `off`, `0`, `false` or `disabled`: no metrics of single operations on logs and keys |
| `KISEKI_PPROF_OUT` | none | File for a CPU profile. Only in a build with the feature `pprof` |

### Inner limits

For tests and measurements. Leave them alone unless you have measured that one is in the way.

| Variable | Default | What |
|---|---|---|
| `KISEKI_DECRYPT_CACHE_TTL_MS` | `30000` | How long decrypted pieces stay in memory. `0`: not at all |
| `KISEKI_COMPOSITION_CACHE_ENTRIES` | `65536` | Files whose metadata is kept in memory |
| `KISEKI_COMPOSITION_PENDING_MAX` | `65536` | Changes of metadata that wait for a store |
| `KISEKI_GATEWAY_READ_RETRY_BUDGET_MS` | `1000`, also the most | How long a read waits for this node to catch up |
| `KISEKI_HYDRATOR_POLL_MS` | `100` | How often a node looks for new entries of a log |
| `KISEKI_HYDRATOR_BATCH` | `4000` | 1 to 20000: entries taken at once |
| `KISEKI_HYDRATOR_TRANSIENT_RETRIES` | `100` | Tries before it stops at an entry |
| `KISEKI_WATERMARK_ADVANCE_INTERVAL_MS` | `5000` | How often a shard asks up to where its log can go |
| `KISEKI_LOG_SEQUENCE_PRECHECK` | off | `1`, `true`, `on` or `yes`. Single node only |
| `KISEKI_RAFT_SNAPSHOT_LOGS` | `4000` | Entries between two snapshots of a shard |
| `KISEKI_RAFT_THREADS` | half the processors, at least 4 | Threads for Raft |
| `KISEKI_RAFT_MAX_RPC_BYTES` | 128 MiB | Largest message between nodes. The same on all nodes |
| `KISEKI_RAFT_REPLICATION_BYTE_BUDGET` | a quarter of that | Entries sent at once, in bytes |
| `KISEKI_RAFT_PER_PEER_MAX` | `256` | Connections that a node takes from another one |
| `KISEKI_RAFT_CONN_POOL_PER_PEER` | `256` | Connections that it opens to another one |
| `KISEKI_AUX_MUX_CONNS_PER_PEER` | `4` | Connections for records of confirmed writes |
| `KISEKI_INTENT_PULL_INTERVAL_MS` | `5000` | How often a leader fetches confirmed writes that it has not got itself |
| `KISEKI_INTENT_FAN_BATCH_MAX` | `64` | Records sent at once |
| `KISEKI_INTENT_FAN_BATCH_TIMEOUT_US` | `500` | How long such a batch is gathered |
| `KISEKI_INTENT_TOPUP_TIMEOUT_MS` | `100` | How long a write waits for the first voters before it asks the others |
| `KISEKI_INTENT_BACKLOG_LIMIT` | `8000` | So many uncommitted writes, and new ones have to wait. `0`: no limit |
| `KISEKI_INTENT_EPOCH_ROTATE` | `8192` | Records in one section of their store |
| `KISEKI_COMMITTER_PIPELINE_DEPTH` | `2` | 0 to 8: batches on their way at once |
| `KISEKI_COMMITTER_MIN_PIPELINE_BATCH` | `250` | Up to 1000: smallest batch for that |

### Variables without effect

`KISEKI_BACKUP_…` were meant for a backup that [does not exist](../operate/backup.md); with `KISEKI_BACKUP_BACKEND` set the node logs an error.
`KISEKI_NATIVE_IBVERBS_…` and `KISEKI_NATIVE_LIBFABRIC_…` belong to code for RDMA that no shipped program runs.

## What the production profile refuses

`kiseki-server` and `kiseki-keyserver` do not start under `KISEKI_PROFILE=production`, which is the default, if

- the memory that holds keys cannot be locked (`LimitMEMLOCK=infinity`), or core dumps cannot be turned off.

`kiseki-server` also refuses

- to run without TLS, also alone;
- a voter that is listed by its IP address, and two voters on one host;
- a certificate that does not have exactly one `spiffe://cluster/fabric/<host>`, with this node's host in `KISEKI_RAFT_PEERS`;
- another list of nodes, or other addresses, than at its first start, but for nodes that were evicted. So no node can be added;
- `KISEKI_ADMIN_AUTH_DISABLED=true`;
- `KISEKI_DEV_INSECURE_MASTER_KEY` and the switches for tests (`KISEKI_ENABLE_TEST_KNOBS`, `KISEKI_RAFT_FAKE_RTT_US`).

`kiseki-keyserver` also refuses

- to run without `KISEKI_KEYSERVER_AUDIT_ADDRS`;
- a `KISEKI_KEYSERVER_SHRED_WINDOW_SECS` of less than 24 hours, and a `KISEKI_KEYSERVER_RETIRED_KEEP_DAYS` of less than 3.

Under `dev` and `test` most of these are warnings. **Under `dev` without TLS the first tenant's buckets are open to everybody.**

## The data directory

Every store is a directory, not a file.

```
KISEKI_DATA_DIR/
  disk-id                   which disk this is, for the other nodes
  raft/                     the logs of the shards and of the control plane
  kiseki-tier-paths.json    where the next four are
  kiseki/                   small-object, intent-store, composition-meta and chunk-meta,
                            if they are not on a mount of their own: <mount>/kiseki/…
  chunks/data.dev           the data of files, if KISEKI_RAW_DEVICES is not set
  metadata/views/           how far each reader of a log has come
  keys/                     a store of this node that holds no key of your data
  tuning/                   what `kiseki-admin tuning set` has stored
  audit-spool/              audit records that are not in the audit log yet
  starts                    how often the node has started
  latest-key-epoch
```

- Copy or restore it as a whole and with the node stopped ([Backup](../operate/backup.md)). Delete no part of it.
- Leave it on SSD or NVMe. Every write waits for the logs in `raft/`.

## kiseki-keyserver {#keyserver}

| Variable | Default | What |
|---|---|---|
| `KISEKI_KEYSERVER_NODE_ID` | needed | Its number, 1 or more |
| `KISEKI_KEYSERVER_PEERS` | none: **a single keyserver** | All of them, this one too: `1=ks1.example.com:9401,…`. Its own entry is also where it listens. Refuses a list without itself, and an id or address that is there twice |
| `KISEKI_KEYSERVER_GRPC_ADDR` | `0.0.0.0:9400` | Where storage nodes and administrators reach it |
| `KISEKI_DATA_DIR` | needed | Its data directory, on ext4 or XFS |
| `KISEKI_CA_PATH`, `KISEKI_CERT_PATH`, `KISEKI_KEY_PATH` | needed | The CA, its certificate with `spiffe://cluster/keyserver/<name>`, and the key. [**Never change the key file**](../install/certificates.md#6-bring-them-to-the-machines) |
| `KISEKI_CRL_PATH` | none | Revoked certificates, read at the start |
| `KISEKI_PROFILE` | `production` | As that of the storage nodes |
| `KISEKI_KEYSERVER_AUDIT_ADDRS` | needed in production | `host:port,…` of all storage nodes: `KISEKI_MGMT_ADDR`, or port 9100 where there is none. They record rotations and deletions of keys before these are done |
| `KISEKI_KEYSERVER_AUDIT_CA_PATH`, `…_CERT_PATH`, `…_KEY_PATH` | its own | For these connections, if the storage nodes have another CA. All three or none |
| `KISEKI_KEYSERVER_SHRED_WINDOW_SECS` | `86400` | How long a tenant can object when a cluster administrator destroys its key. At least 24 hours in production |
| `KISEKI_KEYSERVER_RETIRED_KEEP_DAYS` | `7` | How long nothing may have been sealed with an old system key before it counts as unused. At least 3 in production |
| `KISEKI_SPIFFE_SOCKET` | none | As [above](#keys): a file, from which the key is made that seals the data directory |
| `RUST_LOG` | `info` | What is logged |

## kiseki-admin

Options on the command line win over these.

| Variable | Default | What |
|---|---|---|
| `KISEKI_CONTROL` | none | `host:port,…` of the storage nodes: `KISEKI_MGMT_ADDR`, or port 9100 |
| `KISEKI_KEYSERVER` | none | `host:port,…` of the keyservers, port 9400 |
| `KISEKI_ADMIN_CA`, `KISEKI_ADMIN_CERT`, `KISEKI_ADMIN_KEY` | none | The CA, your certificate and its key |
| `KISEKI_ENDPOINT` | `http://localhost:9090` | The node for commands that go over HTTP |
| `KISEKI_ADMIN_TOKEN` | none | The token for these. There is no option for it, because others can see the options of a command |
| `KISEKI_IDP_FETCH_CA`, `HTTPS_PROXY` | none | For `identity-provider sync` |

## kiseki-client

| Variable | Default | What |
|---|---|---|
| `KISEKI_CA_PATH`, `KISEKI_CERT_PATH`, `KISEKI_KEY_PATH` | none | The CA, the tenant's certificate and its key |
| `KISEKI_TOKEN_FILE` | none | A file with a [token](../clients/fuse-mount.md#who-the-mount-is) that says who the mount is |
| `KISEKI_CACHE_POOL_ID` | none | The [pool](../clients/client-cache.md) that `kiseki-client stage` has made for this mount |
| `KISEKI_NATIVE_GATEWAY_POOL` | `16` | Connections to a node |
| `KISEKI_KEY_HEALTH_INTERVAL_MS` | `30000`, also the most | How often a mount asks whether the tenant's key is still there |
| `KISEKI_MAX_DISCONNECT_SECONDS` | `300`, also the most | Without an answer for so long, a mount drops its cache and its unsent writes, and answers `EIO` |

## The C and Python libraries

What the program says itself wins over these ([Python and C](../clients/python-and-c.md)).

| Variable | Default | What |
|---|---|---|
| `KISEKI_CA_PATH`, `KISEKI_CERT_PATH`, `KISEKI_KEY_PATH`, `KISEKI_TOKEN_FILE`, `KISEKI_CACHE_POOL_ID`, `KISEKI_KEY_HEALTH_INTERVAL_MS`, `KISEKI_MAX_DISCONNECT_SECONDS` | | As for [kiseki-client](#kiseki-client) |
| `KISEKI_CACHE_DIR` | none: no cache | The directory of the cache |
| `KISEKI_CACHE_MODE` | what the tenant's policy says | `organic`, `pinned` or `bypass`. Any other word is an error |
| `KISEKI_CACHE_L2_MAX` | what the tenant's policy says | Its size, in bytes |
