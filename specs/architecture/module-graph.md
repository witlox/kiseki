# Module Graph — Kiseki

**Status**: Architect phase. Crate set aligned with ADR-016, -041, -042,
-043 and -057 in Phase 23e.

Maps bounded contexts to Rust crates. Every module traces to a spec
artifact. Go removed per ADR-027 — single-language Rust.

---

## Rust workspace (core)

```
kiseki/
├── Cargo.toml                    (workspace root)
├── crates/
│   ├── kiseki-common/            ← shared types, HLC, errors
│   ├── kiseki-crypto/            ← FIPS AEAD, envelope, TenantKmsProvider (ADR-028)
│   ├── kiseki-raft/              ← Shared Raft: config, log store, transport
│   ├── kiseki-log/               ← Log context: delta, shard, Raft
│   ├── kiseki-block/             ← Raw block device I/O: DeviceBackend, bitmap allocator (ADR-029)
│   ├── kiseki-chunk/             ← Chunk Storage: placement, EC, device, GC
│   ├── kiseki-chunk-cluster/     ← Cross-node chunk replication and EC fan-out over the fabric (ADR-041)
│   ├── kiseki-composition/       ← Composition context: namespace, refcount
│   ├── kiseki-view/              ← View Materialization: stream processors
│   ├── kiseki-gateway/           ← Protocol Gateway: NFSv3, NFSv4.x + pNFS (ADR-038), S3, native data service (ADR-042)
│   ├── kiseki-client/            ← Native Client: transport, cache, C FFI, PyO3
│   ├── kiseki-fuse/              ← Safe libfuse 3.x wrapper (ADR-043)
│   ├── kiseki-fuse-sys/          ← libfuse bindgen bindings only (ADR-043)
│   ├── kiseki-keymanager/        ← Key Management: system key manager (HA)
│   ├── kiseki-transport/         ← Transport abstraction: TCP, libfabric/CXI
│   ├── kiseki-proto/             ← Generated protobuf/gRPC
│   ├── kiseki-audit/             ← Audit log: append-only, export
│   ├── kiseki-tracing/           ← Tracing and operator alerting (ADR-057)
│   ├── kiseki-backup/            ← Backup / DR: sealed snapshots (ADR-016)
│   ├── kiseki-advisory/          ← Workflow Advisory: runtime, router, budgets
│   ├── kiseki-control/           ← Control Plane: tenancy, IAM, policy (ADR-027)
│   ├── kiseki-server/            ← Storage node binary
│   ├── kiseki-acceptance/        ← BDD tests (cucumber-rs), test-only
│   └── kiseki-profile/           ← Performance driver, test-only
```

## Control plane (Rust — ADR-027)

```
crates/
  └── kiseki-control/             ← Control plane: tenancy, IAM, policy,
                                    flavor, federation, namespace, retention,
                                    maintenance, advisory policy,
                                    cluster topology (ADR-033: NamespaceShardMapStore,
                                    ADR-034: merge candidate scanner,
                                    ADR-035: NodeRecord, DrainOrchestrator)
```

Depends only on `kiseki-common` + `kiseki-proto` + `kiseki-tracing` (crate-graph firewall, ADR-057).

## Shared

```
proto/
├── kiseki/v1/
│   ├── common.proto              ← HLC, WallTime, TenantId, ChunkId, etc.
│   ├── log.proto                 ← Delta, DeltaEnvelope, ShardInfo
│   ├── chunk.proto               ← Envelope, AffinityPoolId
│   ├── cluster_chunks.proto      ← ClusterChunkService (ADR-042)
│   ├── key.proto                 ← KeyManagerService, TenantKeyStoreService
│   ├── control.proto             ← ControlService
│   ├── admin.proto               ← AdminService (snapshots)
│   ├── storage_admin.proto       ← StorageAdminService (ADR-025)
│   ├── gateway_data.proto        ← GatewayDataService (ADR-042)
│   ├── uploads.proto             ← UploadService (ADR-040 §D11)
│   └── advisory.proto            ← WorkflowAdvisoryService (ADR-021)
```

---

## Bounded context → module mapping

| Bounded context | Primary module | Language | Binary |
|---|---|---|---|
| Log | `kiseki-log` | Rust | kiseki-server |
| Block I/O | `kiseki-block` | Rust | kiseki-server |
| Chunk Storage | `kiseki-chunk` | Rust | kiseki-server |
| Composition | `kiseki-composition` | Rust | kiseki-server |
| View Materialization | `kiseki-view` | Rust | kiseki-server |
| Protocol Gateway (NFS, pNFS, S3, native) | `kiseki-gateway` | Rust | kiseki-server |
| Native Client | `kiseki-client`, `kiseki-fuse` | Rust | kiseki-client-fuse |
| Key Management (system) | `kiseki-keymanager` | Rust | kiseki-keyserver |
| Key Management (tenant KMS integration) | `kiseki-crypto` | Rust | (library) |
| Control Plane | `kiseki-control` | Rust | kiseki-server (or standalone) |
| Audit | `kiseki-audit` | Rust | kiseki-server |
| Workflow Advisory (cross-cutting) | `kiseki-advisory` | Rust | kiseki-server |

---

## Dependency graph

```
                    kiseki-common
                    /     |     \
                   /      |      \
            kiseki-crypto  |   kiseki-transport
              /    |    \  |      |
             /     |     \ |      |
     kiseki-log    |   kiseki-keymanager
        |    \     |
        |     \    |
 kiseki-composition kiseki-audit
        |
        |
   kiseki-chunk ← kiseki-crypto
        |
        |
   kiseki-view
        |
      kiseki-gateway
           |
   kiseki-client ← kiseki-transport
```

**Dependency rules (acyclic)**:
- `kiseki-common` depends on nothing (types only)
- `kiseki-crypto` depends on `kiseki-common` + aws-lc-rs
- `kiseki-transport` depends on `kiseki-common` + tokio + libfabric-sys (optional)
- `kiseki-log` depends on `kiseki-common` + `kiseki-crypto` + openraft
- `kiseki-audit` depends on `kiseki-common` + `kiseki-crypto`
- `kiseki-keymanager` depends on `kiseki-common` + `kiseki-crypto` + `kiseki-raft` + `kiseki-transport` (mTLS for the key group and its gRPC) + `kiseki-audit` + `kiseki-proto` + `kiseki-tracing` + openraft. It builds the `kiseki-keyserver` binary (`src/bin/kiseki-keyserver.rs`, GH #109) and never depends on a data-path crate
- `kiseki-block` depends on `kiseki-common` (raw device I/O, bitmap allocator, write-ahead intent journal — a JSON WAL file, `journal.rs`)
- `kiseki-chunk` depends on `kiseki-common` + `kiseki-crypto` + `kiseki-block`
- `kiseki-composition` depends on `kiseki-common` + `kiseki-log` + `kiseki-chunk`
- `kiseki-view` depends on `kiseki-common` + `kiseki-log` + `kiseki-chunk` + `kiseki-crypto`
- `kiseki-gateway` depends on `kiseki-common` + `kiseki-view` + `kiseki-composition` + `kiseki-crypto`
- `kiseki-fuse-sys` contains only bindgen output; `kiseki-fuse` wraps it safely (ADR-043 §D2)
- `kiseki-tracing` depends on `kiseki-common` at most. It sits under the control-plane firewall, because `kiseki-control` depends on it (ADR-057), so a domain-crate dependency here would be a path around the firewall
- `kiseki-chunk-cluster` depends on `kiseki-common` + `kiseki-chunk` + `kiseki-transport` + `kiseki-proto`. It moves sealed chunks and EC fragments between nodes (ADR-041 fabric, I-NG29) and sits below composition: it never depends on `kiseki-log`, `kiseki-composition`, `kiseki-view` or `kiseki-gateway`
- `kiseki-backup` depends on `kiseki-common` + `kiseki-crypto`. It writes ciphertext chunks, log snapshots and control-plane state that `kiseki-server` hands it, and never depends on `kiseki-keymanager`: backups carry no key material (ADR-016)
- `kiseki-client` depends on `kiseki-common` + `kiseki-view` + `kiseki-composition` + `kiseki-chunk` + `kiseki-crypto` + `kiseki-transport` + `kiseki-proto` (unconditional since Phase 19a, for the verified inode kernels; it was already compiled in through `kiseki-gateway`, which the client also depends on and this line omits)
- `kiseki-proto` depends on nothing (generated code)
- `kiseki-advisory` depends on `kiseki-common` + `kiseki-audit` + `kiseki-proto`. Notably: **no data-path crate depends on `kiseki-advisory`** (ADR-021 §1). Shared advisory domain types (`WorkflowRef`, `OperationAdvisory`, the hint enums, **`PoolHandle` and `PoolDescriptor`**) live in `kiseki-common` and are passed by value to data-path operations. `PoolHandle` is an opaque 16-byte tenant-scoped token — the cluster-internal `AffinityPoolId` stays in `kiseki-chunk` and is translated by `kiseki-advisory` when a hint is consumed, preserving the no-cycle rule. The advisory runtime is wired at the `kiseki-server` binary level only.

**Control-plane boundary** (ADR-027, ADR-057): `kiseki-control` depends only on
`kiseki-common` + `kiseki-proto` + `kiseki-tracing`. The crate-graph firewall replaces the
former language wall. Enforced by `make arch-check`.

**No cycles.** Every dependency is downward in the graph.

---

## Binaries and deployment

| Binary | Contains | Deployment |
|---|---|---|
| `kiseki-server` | log + chunk + chunk-cluster + composition + view + gateway + audit + advisory | Every storage node |
| `kiseki-keyserver` | keymanager | Dedicated HA cluster (3-5 nodes) |
| `kiseki-client-fuse` | client + fuse + transport | Compute nodes (workload-side) |
| `kiseki-control` | control plane (Rust, ADR-027) | Management network (3+ instances) |
| `kiseki-cli` | admin CLI (Rust) | Admin workstations (future) |

---

## Crate feature flags

The ibverbs and libfabric/cxi bindings are not feature-gated: they ship in
every binary (ADR-042 §2).

| Crate | Feature | Purpose |
|---|---|---|
| `kiseki-crypto` | `fips` | FIPS 140-2/3 validated backend (aws-lc-rs) |
| `kiseki-chunk` | `compression` | Enable tenant opt-in compression |
| `kiseki-gateway` | (always) | NFS, pNFS, S3, native data service |
| `kiseki-advisory` | (always) | Workflow Advisory & Client Telemetry |

---

## Advisory runtime isolation (ADR-021 §1)

`kiseki-advisory` is compiled into `kiseki-server` but runs on a
**dedicated tokio runtime** separate from the data-path runtime. The
`kiseki-server` binary is responsible for:

1. Instantiating the advisory runtime at process start.
2. Binding a separate gRPC listener for `WorkflowAdvisoryService`.
3. Passing the advisory router's `lookup_handle()` to each data-path
   context so they can resolve `WorkflowRef` → `OperationAdvisory`
   on the hot path (pull-based, non-blocking).
4. Wiring `kiseki-advisory` to `kiseki-audit` for advisory-audit
   event emission (bounded queue, drop-and-record on overflow).
5. Refreshing effective policy from `control/pkg/advisory` via
   `ControlService`.

The `kiseki-client-fuse` binary does **not** host the advisory
runtime — it only consumes the `WorkflowAdvisoryService` client
surface (`DeclareWorkflow`, etc.) and attaches `workflow_ref`
headers to data-path RPCs.
