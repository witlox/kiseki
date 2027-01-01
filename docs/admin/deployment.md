# Deployment

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

This guide covers deploying Kiseki in development, multi-node cluster,
and bare-metal production environments.

---

## Docker Compose (development)

The single-node development stack includes Kiseki plus supporting
services for tracing, KMS, and identity.

### Services

| Service | Image | Ports | Purpose |
|---------|-------|-------|---------|
| `kiseki-server` | `Dockerfile.server` (local build) | 2049, 9000, 9090, 9100, 9101 | Storage node |
| `kiseki-keyserver1..3` | same image, `entrypoint: kiseki-keyserver` | 9400, 9401 (internal) | System key manager group and Internal-mode tenant key group (`docker-compose.keyserver.yml`) |
| `keyserver-pki` | `alpine:3.20` (one-shot) | — | Writes test-only keyserver and node certificates (`tests/e2e/gen-keyserver-pki.sh`) |
| `jaeger` | `jaegertracing/all-in-one:latest` | 4317, 16686 | Distributed tracing (OTLP) |
| `vault` | `hashicorp/vault:1.19` | 8200 | Tenant KMS backend (Transit engine) |
| `keycloak` | `quay.io/keycloak/keycloak:26.0` | 8080 | OIDC identity provider |

### Starting the stack

```bash
# Build and start all services
docker compose up --build

# Run in background for e2e tests
docker compose up --build -d && pytest tests/e2e/
```

### Port map (single-node)

| Port | Protocol | Service |
|------|----------|---------|
| 2049 | TCP | NFS MDS (v3 + v4.1 + v4.2) |
| 9000 | HTTP | S3 gateway |
| 9090 | HTTP | Prometheus metrics + admin dashboard |
| 9100 | gRPC | Data-path (log, chunk, composition, view) |
| 9101 | gRPC | Workflow advisory |
| 9400 | gRPC (mTLS) | `kiseki-keyserver` `KeyManagerService` and `TenantKeyStoreService` (internal, not published) |
| 9401 | Raft (mTLS) | Both key groups' Raft between keyservers, multiplexed (internal, not published) |
| 4317 | gRPC | Jaeger OTLP receiver |
| 16686 | HTTP | Jaeger UI |
| 8200 | HTTP | Vault API |
| 8080 | HTTP | Keycloak admin console |

The pNFS Data Server listens on 2052 inside the container
(`KISEKI_DS_ADDR`, default `0.0.0.0:2052`) but the single-node
`docker-compose.yml` does not publish it, so NFSv4.1 layouts handed to
a host client point at an unreachable port. Add `"2052:2052"` to the
`ports:` list if you test pNFS against this stack.

### Environment (dev defaults)

The development compose file sets these environment variables on the
`kiseki-server` container:

```yaml
KISEKI_DATA_ADDR: "0.0.0.0:9100"
KISEKI_ADVISORY_ADDR: "0.0.0.0:9101"
KISEKI_S3_ADDR: "0.0.0.0:9000"
KISEKI_NFS_ADDR: "0.0.0.0:2049"
KISEKI_METRICS_ADDR: "0.0.0.0:9090"
KISEKI_DATA_DIR: "/data"
KISEKI_BOOTSTRAP: "true"
KISEKI_ALLOW_PLAINTEXT_NFS: "true"       # dev only — no Cluster CA
KISEKI_INSECURE_NFS: "true"              # dev only
KISEKI_ADMIN_AUTH_DISABLED: "true"       # dev only — /admin and /ui unauthenticated
KISEKI_CLUSTER_INFO_PUBLIC: "true"       # dev only
KISEKI_COMPOSITION_FLUSH_INTERVAL_MS: "100"  # composition group commit (loss window)
OTEL_EXPORTER_OTLP_ENDPOINT: "http://jaeger:4317"
OTEL_SERVICE_NAME: "kiseki-server"
OTEL_TRACES_SAMPLER_ARG: "1.0"
```

> **Warning — compose redeploys can lose acknowledged data.** The image
> has no `USER` line, so the server runs as root. The ADR-049 tier
> resolver prefers any writable NVMe/SSD mount over `KISEKI_DATA_DIR`
> for the inline small-object and metadata tiers, and on a host whose
> root filesystem is NVMe/SSD that mount is `/` — the container's
> writable layer, not the `/data` volume — so recreating the container
> discards acknowledged inline data and metadata. ADR-049 rev 7 (tier
> paths must lie on persistent storage) is **specified, not built**;
> see [the escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-12-adr049-tier-resolver-picks-unusable-mounts.md).
> Treat compose stacks as disposable, or check
> `/data/kiseki-tier-paths.json` inside the container: every path in
> it should start with `/data`.

The `KISEKI_BOOTSTRAP=true` flag tells the node to create an initial
shard on first start, enabling immediate use without manual cluster
initialization.

### Vault (dev mode)

Vault runs in dev mode with the root token `kiseki-e2e-token`. This is
suitable only for development and testing. The Transit secrets engine is
used by Kiseki as a tenant KMS backend (ADR-028 Provider 2).

```bash
# Verify Vault is ready
curl http://localhost:8200/v1/sys/health
```

### Keycloak (dev mode)

Keycloak runs with `start-dev` and default admin credentials
(`admin`/`admin`). Configure OIDC realms for tenant identity provider
integration.

---

## Docker Compose (3-node cluster)

The multi-node compose file (`docker-compose.3node.yml`) deploys a
3-node Raft cluster for testing consensus, replication, and failover.

### Starting

```bash
docker compose -f docker-compose.3node.yml up --build -d

# Run multi-node tests (the e2e helpers default to docker-compose.3node.yml;
# extra overlays go in KISEKI_E2E_COMPOSE_OVERLAYS, ':'-separated)
pytest tests/e2e/test_multi_node.py
```

### Node configuration

All three nodes share the same Raft peer list and each has a unique
`KISEKI_NODE_ID`:

| Node | Node ID | Data gRPC | Advisory gRPC | S3 | Metrics / UI | Raft |
|------|---------|-----------|---------------|----|--------------|------|
| `kiseki-node1` | 1 | `localhost:9100` | `localhost:9101` | `localhost:9000` | `localhost:9090` | `9300` (internal) |
| `kiseki-node2` | 2 | `localhost:9110` | `localhost:9111` | `localhost:9010` | `localhost:9091` | `9300` (internal) |
| `kiseki-node3` | 3 | `localhost:9120` | `localhost:9121` | `localhost:9020` | `localhost:9092` | `9300` (internal) |

Node 1 additionally publishes NFS (`2049`) and the native TCP-framed
port (`9103`).

The Raft peer list is configured identically on all nodes:

```
KISEKI_RAFT_PEERS=1=kiseki-node1:9300,2=kiseki-node2:9300,3=kiseki-node3:9300
```

Node 1 is the bootstrap node. Each node mounts an independent data
volume (`node1-data`, `node2-data`, `node3-data`) at `/data` — but see
the redeploy warning above: tier stores can land outside it.

This file also sets `KISEKI_RAFT_FLUSH_INTERVAL_MS=100`. On a 3-node
cluster that variable is ignored
([escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-14-raft-flush-interval-is-inert-in-multi-node.md)).

### Verifying cluster health

```bash
# /health is a readiness probe: "OK" (200) once the node holds its system
# master key from the keyserver group, 503 until then (GH #109). The compose
# healthchecks use it, so `docker compose up --wait` means "can serve data".
for port in 9090 9091 9092; do
  curl -fs http://localhost:$port/health && echo " :$port OK" || echo " :$port DOWN"
done

# View cluster status via the admin dashboard
open http://localhost:9090/ui
```

---

## Bare metal deployment

### Build from source

Prerequisites: Rust stable toolchain, protobuf compiler (`protoc`),
OpenSSL development headers, `pkg-config`.

```bash
# Clone and build
git clone https://github.com/your-org/kiseki.git
cd kiseki

# Release build (all binaries)
cargo build --release

# Binaries produced:
# target/release/kiseki-server   — storage node (includes the key manager,
#                                  control plane and all gateways in-process)
# target/release/kiseki-admin    — operator CLI (HTTP, metrics port :9090)
# target/release/kiseki-storage  — StorageAdminService CLI (gRPC, data port :9100)
# target/release/kiseki-client   — client CLI, incl. FUSE mount (`kiseki-client mount`)
```

There is no separate key-server, control-plane or `kiseki-client-fuse`
binary. A dedicated system key-manager service is the ADR-007 design;
**specified, not built** — see [Key Management](key-management.md).

Optional feature flags:

```bash
# Enable CXI/Slingshot transport (requires libfabric)
cargo build --release --features kiseki-transport/cxi

# Enable RDMA verbs transport
cargo build --release --features kiseki-transport/verbs
```

Compression needs no feature: a tenant's admin turns it on with
[`kiseki-admin compression`](../api/cli.md#compression).

### Disk layout

Each storage node should follow the recommended disk layout:

```
Server node:
  System partition (RAID-1 on 2x SSD):
    /var/lib/kiseki/raft/               Raft logs (one fjall db per shard)
    /var/lib/kiseki/keys/epochs/        Key epoch metadata
    /var/lib/kiseki/chunks/meta/        Chunk extent index
    /var/lib/kiseki/small/objects/      Small-file inline content
    /var/lib/kiseki/metadata/           Compositions + persistent views
    /var/lib/kiseki/tuning/             ADR-025 tuning parameters
    /var/lib/kiseki/config/             Node config, TLS certs

  Data devices (JBOD, managed by Kiseki):
    /dev/nvme0n1 -> pool "fast-nvme"
    /dev/nvme1n1 -> pool "fast-nvme"
    /dev/sda     -> pool "bulk-ssd"
    /dev/sdb     -> pool "cold-hdd"
```

JBOD for data devices, RAID-1 for the system partition. Kiseki manages
data durability via EC/replication across JBOD members. The system
partition uses RAID-1 because the metadata stores and the Raft log must
survive a single disk failure without Kiseki's own repair mechanism.
Every one of those stores is a fjall database — a directory, not a file
(ADR-022 rev-7); see
[`admin/configuration.md`](configuration.md) for the full layout.

The layout above is where the stores land when the ADR-049 tier
resolver falls back to the data directory. If another writable NVMe/SSD
mount exists, the small-object, intent, composition and chunk-metadata
stores may open at `<mount>/kiseki/<tier>` instead — check
`/var/lib/kiseki/kiseki-tier-paths.json` after first boot and make sure
every path is on the RAID-1 system partition. Running as the `kiseki`
user with `ProtectSystem=strict` (below) keeps `/` unwritable and so
out of the resolver's reach.

### systemd unit: kiseki-server

```ini
[Unit]
Description=Kiseki Storage Node
After=network-online.target
Wants=network-online.target
StartLimitIntervalSec=300
StartLimitBurst=5

[Service]
Type=simple
User=kiseki
Group=kiseki
ExecStart=/usr/local/bin/kiseki-server
Restart=on-failure
RestartSec=5

# Environment
Environment=KISEKI_DATA_ADDR=0.0.0.0:9100
Environment=KISEKI_ADVISORY_ADDR=0.0.0.0:9101
Environment=KISEKI_S3_ADDR=0.0.0.0:9000
Environment=KISEKI_NFS_ADDR=0.0.0.0:2049
Environment=KISEKI_METRICS_ADDR=0.0.0.0:9090
Environment=KISEKI_DATA_DIR=/var/lib/kiseki
Environment=KISEKI_NODE_ID=1
Environment=KISEKI_RAFT_PEERS=1=node1.example.com:9300,2=node2.example.com:9300,3=node3.example.com:9300
Environment=KISEKI_RAFT_ADDR=0.0.0.0:9300

# TLS (CA, cert and key must all be set; KISEKI_CRL_PATH covers some listeners only)
Environment=KISEKI_CA_PATH=/etc/kiseki/tls/ca.crt
Environment=KISEKI_CERT_PATH=/etc/kiseki/tls/server.crt
Environment=KISEKI_KEY_PATH=/etc/kiseki/tls/server.key

# Admin HTTP surface (/admin, /ui) — see dashboard.md
Environment=KISEKI_ADMIN_TOKEN=<32+ random bytes, e.g. openssl rand -hex 32>

# Observability
Environment=OTEL_EXPORTER_OTLP_ENDPOINT=http://jaeger.internal:4317
Environment=OTEL_SERVICE_NAME=kiseki-server
Environment=RUST_LOG=kiseki=info

# Security hardening
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
ReadWritePaths=/var/lib/kiseki
PrivateTmp=yes
MemoryDenyWriteExecute=yes
LimitCORE=0

[Install]
WantedBy=multi-user.target
```

### System key manager

No separate key-manager binary or unit ships. The key manager runs
inside each `kiseki-server` process and persists its epochs under
`$KISEKI_DATA_DIR/keys/epochs/`. A dedicated, Raft-replicated
`kiseki-keyserver` on its own hosts (ADR-007, I-K12) is **specified,
not built**. See [Key Management](key-management.md#system-key-manager).

### systemd unit: FUSE client (`kiseki-client mount`)

```ini
[Unit]
Description=Kiseki FUSE Client
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=root
ExecStart=/usr/local/bin/kiseki-client mount \
  --seeds node1.example.com:9103,node2.example.com:9103,node3.example.com:9103 \
  --mountpoint /mnt/kiseki --cache-dir /var/cache/kiseki --cache-max 50GiB
ExecStop=/bin/fusermount -u /mnt/kiseki
Restart=on-failure
RestartSec=5

LimitMEMLOCK=infinity

[Install]
WantedBy=multi-user.target
```

`--seeds` dials the native TCP-framed port (9103) of the first
reachable node; `--endpoint kiseki://host:9103` also works. The directory of the
cache has to be there, and a mount of root keeps more than 10 GiB only if a cluster admin
allows it ([Client Cache](../guide/client-cache.md)).

On a cluster that has TLS the client needs the cluster's CA, the tenant's
certificate and its key, in `KISEKI_CA_PATH` / `KISEKI_CERT_PATH` /
`KISEKI_KEY_PATH` or as `--ca` / `--cert` / `--key`.

> **Warning — without a certificate the FUSE client connects in
> plaintext.** Then data crosses the network in the clear: keep such
> clients on a trusted, isolated network. Client-side encryption is not
> built, with TLS either: the server sees the content. Recorded in
> §2 of [`2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).

---

## Configuration checklist

Before starting a production cluster, verify the following:

### TLS certificates

- [ ] Cluster CA certificate generated and distributed to all nodes
- [ ] Per-node server certificate signed by Cluster CA
- [ ] Per-tenant client certificates signed by Cluster CA
- [ ] For each tenant an admin's certificate (`OU=tenant-admin`, with a name), and
      [rights](../api/cli.md#rights) for its buckets: until they are set, a bucket is closed
- [ ] Revocation plan: `KISEKI_CRL_PATH` set on every node and keyserver,
      and a restart after each CRL update (the CRL is read at start-up only
      — see [Configuration](configuration.md#tls--mtls))
- [ ] Certificate SANs include all node hostnames and IP addresses
- [ ] All certificates use ECDSA P-256 or RSA 2048+ keys

### Data directories

- [ ] `KISEKI_DATA_DIR` is **set** (unset = in-memory, all data lost on
      restart), exists, and is owned by the `kiseki` user
- [ ] After first boot, every path in `$KISEKI_DATA_DIR/kiseki-tier-paths.json`
      is on persistent, redundant storage
- [ ] `kiseki-admin status` shows no `SHARED DISK`: metadata and small files have
      a disk of their own (see [Capacity planning](../performance/capacity-planning.md))
- [ ] System partition has sufficient capacity for metadata (see
  [Capacity Planning](../operations/capacity.md))
- [ ] Data devices formatted and accessible (raw block or file-backed)
- [ ] Separate RAID-1 for system partition

### Bootstrap

- [ ] Exactly one node has `KISEKI_BOOTSTRAP=true` on first start
- [ ] After initial bootstrap, set `KISEKI_BOOTSTRAP=false` on the
  bootstrap node (or remove the variable)
- [ ] `KISEKI_RAFT_PEERS` is identical on all nodes
- [ ] `KISEKI_NODE_ID` is unique per node and greater than 0 (0 or a
      single-entry peer list silently starts a single-node deployment)
- [ ] `KISEKI_ADMIN_TOKEN` set (and `KISEKI_CLIENT_TOKEN` if clients
      bootstrap via `/cluster/info`); `KISEKI_ADMIN_AUTH_DISABLED` unset.
      Operators set the same `KISEKI_ADMIN_TOKEN` for `kiseki-admin`
      (see [Cluster Management](cluster-management.md))

### Network

- [ ] Data-fabric ports (9100, 9101) reachable between all nodes
- [ ] Raft port (9300) reachable between all nodes
- [ ] Metrics port (9090) accessible to monitoring infrastructure
- [ ] NFS MDS port (2049) accessible to clients
- [ ] pNFS DS port (2052) accessible to clients — required for NFSv4.1 Flex Files layout reads; the MDS issues a LAYOUTGET pointing the client at this port
- [ ] S3 port (9000) accessible to clients
- [ ] Management network separated from data fabric (recommended)

### Observability

- [ ] Jaeger or OTLP-compatible collector endpoint configured
- [ ] Prometheus scrape target added for each node's `:9090/metrics`
- [ ] `RUST_LOG` level set appropriately (production: `kiseki=info`)

---

## Health verification

After deployment, verify the cluster is healthy:

### HTTP health endpoint

```bash
# Liveness only: returns "OK" whenever the metrics HTTP server is up.
# It does not check Raft, storage or key-manager readiness.
curl http://node1:9090/health
```

### Prometheus metrics

```bash
# Verify metrics are being exported
curl -s http://node1:9090/metrics | head -20
```

### Admin dashboard

Open `http://node1:9090/ui` in a browser. The dashboard shows:

- Cluster health (nodes healthy / total)
- Gateway requests served
- Data written and read

The "Raft entries" and "connections" cards read metrics that are
registered but never updated, so they stay at 0 — see
[Monitoring](monitoring.md#registered-metrics).

Any node in the cluster serves the full cluster-wide view by scraping
metrics from its peers.

### Raft consensus

Verify that the Raft cluster has elected a leader:

```bash
# Per-shard leader map (admin token required unless auth is disabled;
# kiseki-admin cannot send one, so use curl when auth is on)
curl -fsS -H "Authorization: Bearer $KISEKI_ADMIN_TOKEN" \
  http://node1:9090/admin/topology/shards | jq .
```

### S3 connectivity

```bash
# Test S3 access (if a tenant namespace is configured)
aws --endpoint-url http://node1:9000 s3 ls
```

### NFS connectivity

```bash
# Test NFS mount
mount -t nfs node1:/ /mnt/kiseki -o vers=4.2
```

### FUSE client

```bash
# Mount via FUSE (on a compute node)
kiseki-client mount --endpoint kiseki://node1:9103 --mountpoint /mnt/kiseki
ls /mnt/kiseki
```
