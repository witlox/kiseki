<p align="center">
  <img src="logo.png" alt="kiseki" width="400">
</p>

<p align="center">
  <a href="https://github.com/witlox/kiseki/actions/workflows/ci.yml"><img src="https://github.com/witlox/kiseki/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/witlox/kiseki/actions/workflows/formal-verification.yml"><img src="https://github.com/witlox/kiseki/actions/workflows/formal-verification.yml/badge.svg" alt="Formal Verification"></a>
  <a href="https://codecov.io/gh/witlox/kiseki"><img src="https://codecov.io/gh/witlox/kiseki/branch/main/graph/badge.svg" alt="Coverage"></a>
  <a href="https://github.com/witlox/kiseki/blob/main/LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="License"></a>
  <a href="https://github.com/witlox/kiseki"><img src="https://img.shields.io/badge/rust-stable-orange.svg" alt="Rust"></a>
  <a href="https://witlox.github.io/kiseki/"><img src="https://img.shields.io/badge/docs-mdbook-blue.svg" alt="Docs"></a>
</p>

---

Distributed storage system for HPC/AI workloads. Kiseki (軌跡 — *trajectory*) manages encrypted, content-addressed data across Slingshot, InfiniBand, RoCEv2, and TCP fabrics with S3 and NFS gateways, per-shard Raft consensus, and client-side caching on compute-node NVMe.

## Design Principles

- **Encryption-native** — all data encrypted at rest and in transit (AES-256-GCM, FIPS 140-2/3 via aws-lc-rs). No plaintext past the gateway boundary.
- **Post-quantum key exchange** — TLS 1.3 handshakes negotiate the hybrid group X25519MLKEM768 (ML-KEM-768 per FIPS 203, concatenated with classical X25519), closing the harvest-now-decrypt-later window on recorded fabric traffic.
- **Multi-tenant isolation** — per-tenant encryption keys, zero-trust admin boundary, HMAC-keyed chunk IDs, scoped audit trail
- **HPC fabric-first** — Slingshot CXI, InfiniBand, RoCEv2 with automatic failover to TCP+TLS. GPU-direct for NVIDIA and AMD.
- **Client-side caching** — two-tier (L1 memory + L2 NVMe) cache, and staging of training datasets before a job.
- **Raft per shard** — independent consensus groups, dynamic membership, persistent log, automatic split at threshold
- **Formally verified invariants** — 24 in-place [Anneal](https://github.com/google/anneal) MIR units (153 live Rust functions, zero code duplication) and 5 mechanized Lean 4 distributed protocol & crash-recovery proofs across all 19 invariant families

## Architecture

```
Clients          FUSE mount / Python SDK / C FFI / S3 / NFS
                          │
Gateways         S3 (SigV4) ─── NFS (Kerberos/AUTH_SYS)
                          │
Data Plane       Composition → Log (Raft per shard) → Chunk (EC on devices)
                          │
Control Plane    Tenancy · IAM · Quota · Federation · Compliance · Advisory
                          │
Key Management   Internal · Vault · AWS KMS · Azure Key Vault · GCP Cloud KMS
                          │
Transports       CXI / InfiniBand / RoCEv2 / TCP+TLS
```

Integrates with [Lattice](https://github.com/witlox/lattice) (workload scheduling),
[Pact](https://github.com/witlox/pact) (node configuration).

## Installation

Download pre-built binaries from the [latest release](https://github.com/witlox/kiseki/releases/latest):

```bash
# Server (storage nodes) — pick your arch
curl -LO https://github.com/witlox/kiseki/releases/latest/download/kiseki-server-x86_64.tar.gz
tar xzf kiseki-server-x86_64.tar.gz -C /usr/local/bin/

# Client (compute nodes) — pick your arch
curl -LO https://github.com/witlox/kiseki/releases/latest/download/kiseki-client-x86_64.tar.gz
tar xzf kiseki-client-x86_64.tar.gz -C /usr/local/bin/

# Admin CLI (workstation)
curl -LO https://github.com/witlox/kiseki/releases/latest/download/kiseki-server-x86_64.tar.gz
tar xzf kiseki-server-x86_64.tar.gz kiseki-admin -C /usr/local/bin/
```

| Server binaries | Client binaries |
|----------------|----------------|
| `kiseki-server-x86_64` (server + admin CLI) | `kiseki-client-x86_64` (CLI + libkiseki_client + header) |
| `kiseki-server-aarch64` | `kiseki-client-aarch64` |

Or use Docker:

```bash
docker pull ghcr.io/witlox/kiseki:latest
```

## Quick Start

```bash
# Start the full stack (server + Jaeger + Vault + Keycloak)
docker compose up -d

# Admin dashboard
open http://localhost:9090/ui

# Create a bucket and write an object
curl -X PUT http://localhost:9000/my-bucket
curl -X PUT http://localhost:9000/my-bucket/hello.txt -d "hello kiseki"

# Check cluster status
kiseki-admin --endpoint http://localhost:9090 status
```

## CLI Overview

```bash
# Server admin (embedded in kiseki-server binary)
kiseki-server status                    # Cluster health summary
kiseki-server shard list                # List all shards

# Remote admin (from workstation)
kiseki-admin maintenance on             # No new writes on any node, until "off"
kiseki-admin --endpoint http://node:9090 status
kiseki-admin --endpoint http://node:9090 nodes
kiseki-admin --endpoint http://node:9090 events --severity error --hours 1

# Client (compute nodes)
kiseki-client stage --dataset /training/imagenet --cache-dir /cache --endpoint kiseki://node1:9103 --daemon
kiseki-client stage --cache-dir /cache --status
```

## Key Features

| Feature | Description |
|---------|-------------|
| **S3 Gateway** | PUT/GET/HEAD/DELETE, bucket CRUD, multipart, SigV4 auth |
| **NFS Gateway** | NFSv3 + NFSv4.2, AUTH_SYS/Kerberos, per-export config |
| **FUSE Mount** | POSIX read/write/mkdir/symlink, nested directories |
| **Client Cache** | L1 (memory) + L2 (NVMe), pinned/organic/bypass modes |
| **Staging** | `kiseki-client stage` fetches a dataset before a job and hands it to the mount |
| **Erasure Coding** | 4+2, 8+3, degraded reads, automatic repair |
| **Raft Consensus** | Per-shard groups, mTLS, persistent log (fjall), dynamic membership |
| **Transports** | CXI, InfiniBand, RoCEv2, TCP+TLS with automatic failover |
| **GPU-Direct** | NVIDIA cuFile + AMD ROCm for zero-copy training data loading |
| **Encryption** | AES-256-GCM, HKDF-SHA256, FIPS via aws-lc-rs, crypto-shred |
| **TLS** | TLS 1.3 only, hybrid post-quantum key exchange (X25519MLKEM768) |
| **KMS Providers** | Internal, HashiCorp Vault, AWS KMS, Azure Key Vault, GCP Cloud KMS |
| **Authentication** | mTLS, SPIFFE, S3 SigV4, NFS Kerberos, OIDC/JWT (RS256/ES256) |
| **Observability** | Prometheus metrics, structured tracing, OpenTelemetry/Jaeger |
| **Admin UI** | Web dashboard (HTMX + Chart.js), 3-hour metric history, alerts |
| **Federation** | Async cross-site replication, data residency enforcement |
| **Formal Verification** | Lean 4 + Anneal proofs over live compiled Rust MIR & distributed state machines (`0 sorry`) |

## Documentation

Full documentation at **[witlox.github.io/kiseki](https://witlox.github.io/kiseki/)** — or build locally:

```bash
mdbook serve  # http://localhost:3000
```

| Section | Contents |
|---------|----------|
| [User Guide](https://witlox.github.io/kiseki/guide/getting-started.html) | Getting started, S3, NFS, FUSE, Python SDK, client cache |
| [Administration](https://witlox.github.io/kiseki/admin/deployment.html) | Deployment, configuration, monitoring, backup, key management |
| [Architecture](https://witlox.github.io/kiseki/architecture/overview.html) | System design, bounded contexts, data flow, encryption, Raft, Lean 4 formal verification |
| [Security](https://witlox.github.io/kiseki/security/model.html) | Security model, STRIDE analysis, authentication, tenant isolation |
| [API Reference](https://witlox.github.io/kiseki/api/grpc.html) | gRPC, REST, CLI, environment variables |
| [Decisions](https://witlox.github.io/kiseki/decisions/index.html) | 49 Architecture Decision Records |
| [Performance](https://witlox.github.io/kiseki/performance/) | Local profile-driver matrix and GCP perf-cluster results |

## Development

### Build prerequisites

Beyond a Rust toolchain, building the **whole workspace** needs:

| Need | Why | Debian/Ubuntu | Arch |
|---|---|---|---|
| `libclang` | `kiseki-fuse-sys`'s `build.rs` runs `bindgen` over `wrapper.h` to generate the libfuse3 FFI bindings. Without it the build script panics with `Unable to find libclang` — and because it fails in a *build script*, `cargo clippy` reports **no findings** for that crate rather than an error, so a lint sweep can look clean while silently skipping it. | `libclang-dev` | `clang` |
| libfuse3 headers | same crate, via `pkg-config` | `libfuse3-dev` | `fuse3` |
| `bubblewrap`, `python3` | `make verify-lean` sandbox (Anneal ExecSeal Tier 1) | `bubblewrap python3` | `bubblewrap python` |

If `libclang` is missing elsewhere, set `LIBCLANG_PATH` to the directory
containing `libclang.so`. To work without it, exclude the FUSE crates:
`cargo build --workspace --exclude kiseki-fuse-sys --exclude kiseki-fuse`.

```bash
# Build
cargo build --workspace

# Test (~1650 unit + integration tests; CI splits into two
# nextest invocations to dodge a process-wide rustls global-state
# clash in kiseki-chunk-cluster's gRPC + TLS round-trip tests)
cargo nextest run --workspace --exclude kiseki-acceptance \
  --exclude kiseki-chunk-cluster --locked --profile ci
cargo nextest run -p kiseki-chunk-cluster --locked --profile ci

# BDD acceptance tests
cargo test -p kiseki-acceptance

# E2e tests (requires Docker)
docker compose up -d
cd tests/e2e && pytest -ra

# Lint
cargo fmt --check && cargo clippy --workspace --all-targets --locked -- -D warnings
cargo deny check

# Formal verification (24 in-place Anneal MIR units + 5 Lean 4 protocol proofs)
make verify-lean
```

## License

Apache-2.0. See [LICENSE](LICENSE).
