# Architecture Decision Records

All architectural decisions are recorded as ADRs in
[`specs/architecture/adr/`](https://github.com/witlox/kiseki/tree/main/specs/architecture/adr).

53 ADRs: **52 Accepted, 0 Proposed, 1 Rejected** (ADR-046). The last
six Proposed ADRs were settled against the
[correctness theorem](../architecture/theorem.md) on 2026-12-15.
Accepted settles a design, not its enforcement: several of those six
are accepted and not yet built, as the Status column says.

---

## ADR index

| ADR | Title | Status |
|---|---|---|
| [ADR-001](adr/001-pure-rust-no-mochi.md) | Pure Rust, No Mochi Dependency | Accepted |
| [ADR-002](adr/002-two-layer-encryption-model-c.md) | Two-Layer Encryption Model (C) | Accepted |
| [ADR-003](adr/003-system-dek-derivation.md) | System DEK Derivation (Not Storage) | Accepted |
| [ADR-004](adr/004-schema-versioning-and-upgrade.md) | Schema Versioning and Rolling Upgrades | Accepted |
| [ADR-005](adr/005-ec-and-chunk-durability.md) | Erasure Coding and Chunk Durability | Accepted |
| [ADR-006](adr/006-inline-data-threshold.md) | Inline Data Threshold | Accepted |
| [ADR-007](adr/007-system-key-manager-ha.md) | System Key Manager HA via Raft | Accepted |
| [ADR-008](adr/008-native-client-discovery.md) | Native Client Fabric Discovery | Accepted |
| [ADR-009](adr/009-audit-log-sharding.md) | Audit Log Sharding and GC | Accepted |
| [ADR-010](adr/010-retention-hold-enforcement.md) | Retention Hold Enforcement Before Crypto-Shred | Accepted |
| [ADR-011](adr/011-crypto-shred-cache-ttl.md) | Crypto-Shred Cache Invalidation and TTL | Accepted |
| [ADR-012](adr/012-stream-processor-isolation.md) | Stream Processor Tenant Isolation | Accepted |
| [ADR-013](adr/013-posix-semantics-scope.md) | POSIX Semantics Scope | Accepted |
| [ADR-014](adr/014-s3-api-scope.md) | S3 API Compatibility Scope | Accepted |
| [ADR-015](adr/015-observability.md) | Observability Contract | Accepted |
| [ADR-016](adr/016-backup-and-dr.md) | Backup and Disaster Recovery | Accepted |
| [ADR-017](adr/017-dedup-refcount-access-control.md) | Dedup Refcount Metadata Access Control | Accepted |
| [ADR-018](adr/018-runtime-integrity-monitor.md) | Runtime Integrity Monitor | Accepted |
| [ADR-019](adr/019-gateway-deployment-model.md) | Gateway Deployment Model | Accepted |
| [ADR-020](adr/020-workflow-advisory.md) | Workflow Advisory & Client Telemetry | Accepted |
| [ADR-021](adr/021-advisory-architecture.md) | Workflow Advisory Architecture | Accepted |
| [ADR-022](adr/022-storage-backend.md) | Storage Backend -- fjall (Pure Rust) | Accepted |
| [ADR-023](adr/023-protocol-rfc-compliance.md) | Protocol RFC Compliance Scope | Accepted |
| [ADR-024](adr/024-device-management-and-capacity.md) | Device Management, Storage Tiers, and Capacity Thresholds | Accepted |
| [ADR-025](adr/025-storage-admin-api.md) | Storage Administration API | Accepted |
| [ADR-026](adr/026-raft-topology.md) | Raft Topology -- Per-Shard on Fabric (Strategy A) | Accepted |
| [ADR-027](adr/027-single-language-rust-only.md) | Single-Language Implementation -- Rust Only | Accepted |
| [ADR-028](adr/028-external-tenant-kms-providers.md) | External Tenant KMS Providers | Accepted |
| [ADR-029](adr/029-raw-block-device-allocator.md) | Raw Block Device Allocator | Accepted |
| [ADR-030](adr/030-dynamic-small-file-placement.md) | Dynamic Small-File Placement and Metadata Capacity Management | Accepted |
| [ADR-031](adr/031-client-side-cache.md) | Client-Side Cache | Accepted |
| [ADR-032](adr/032-async-gateway-ops.md) | Async GatewayOps | Accepted |
| [ADR-033](adr/033-initial-shard-topology.md) | Initial Shard Topology, Ratio-Floor Splits, and Persistent Namespace Shard Map | Accepted |
| [ADR-034](adr/034-shard-merge.md) | Shard Merge Mechanism | Accepted |
| [ADR-035](adr/035-node-lifecycle-drain.md) | Node Lifecycle and Drain Protocol | Accepted |
| [ADR-036](adr/036-logops-shard-management.md) | LogOps Trait — Shard Management and Consumer Watermarks | Accepted |
| [ADR-037](adr/037-test-infrastructure.md) | Test Infrastructure — Raft Harness and Subsystem Trait Boundaries | Accepted |
| [ADR-038](adr/038-pnfs-layout-and-ds-subprotocol.md) | pNFS Layout and Data Server Subprotocol | Accepted |
| [ADR-039](adr/039-flex-files-mirror-list-encoding.md) | Flexible Files Layout — Mirror-List Encoding | Accepted |
| [ADR-040](adr/040-persistent-metadata-stores.md) | Persistent Metadata Stores (CompositionStore, ViewStore) | Accepted |
| [ADR-041](adr/041-raft-transport-shard-multiplexing.md) | Raft Transport — Shard Multiplexing on a Single Node Port | Accepted |
| [ADR-042](adr/042-native-gateway-data-service.md) | Native Gateway Data Service — gRPC data-plane for native clients | Accepted |
| [ADR-043](adr/043-system-library-ffi.md) | System Library FFI Policy (libfuse 3.x adoption) | Accepted |
| [ADR-044](adr/044-convergent-encryption-for-dedup.md) | Convergent Encryption for Content-Addressed Dedup | Accepted |
| [ADR-045](adr/045-tiered-namespaces-and-per-class-quotas.md) | Tiered Namespaces, Per-Class Quotas, and Placement Steering | Accepted (2026-12-15; §D1–D5 landed) |
| [ADR-046](adr/046-write-coalescing-batched-commit.md) | Write Coalescing — Batched Raft Commit (W1) | Rejected |
| [ADR-047](adr/047-decoupled-write-ack.md) | Decoupled Write Acknowledgment — Quorum-Durable Intent + Async Raft Ordering | Accepted (2026-12-15; built — gate-2 review owed) |
| [ADR-048](adr/048-slab-ec-compactor.md) | Slab-EC Compactor — Amortise EC Fan-Out Across Writes | Accepted (2026-12-15, rev 2) |
| [ADR-049](adr/049-cluster-device-inventory-and-metadata-placement.md) | Cluster-Side Device Inventory and Per-Tier Metadata Placement | Accepted (2026-12-15, rev 7) |
| [ADR-050](adr/050-device-lifecycle-state-and-safe-removal.md) | Device Lifecycle State and Chunk Accounting for Safe Removal (I-D5) | Accepted (2026-12-15, rev 2; not built) |
| [ADR-051](adr/051-chunk-namespace-attribution-for-retention-holds.md) | Chunk to Namespace Attribution so Retention Holds Veto GC (I-C2b) | Accepted (2026-12-15, rev 2; not built) |
| [ADR-056](adr/056-sealed-link.md) | The Sealed Link: Sealed Content Without TLS | Accepted (2027-01-01, rev 3; built over TCP, never run on CXI) |
| [ADR-057](adr/057-audit-emission-and-operator-alerting.md) | Audit Emission at the Enforcement Points, and an Operator Alerting Seam | Accepted |
| [ADR-058](adr/058-s3-access-keys.md) | S3 Access Keys: Who Issues Them, Where They Are, and What an S3 Request Must Show | Accepted (2026-12-26, rev 4) |
| [ADR-059](adr/059-identities-and-rights-inside-a-tenant.md) | Identities and Rights Inside a Tenant | Accepted (2026-12-26) |
| [ADR-060](adr/060-read-pins.md) | Read Pins: One State of a Namespace for a Bounded Time | Accepted (2026-12-28, rev 3) |

---

## ADR template

New ADRs follow this structure:

```markdown
# ADR-NNN: Title

**Status**: Proposed | Accepted | Superseded by ADR-XXX
**Date**: YYYY-MM-DD
**Context**: Why this decision is needed.

## Decision

What was decided and why.

## Consequences

What changes as a result. Trade-offs accepted.

## Alternatives considered

What else was evaluated and why it was rejected.
```

---

## Key decisions by topic

### Language and architecture
- ADR-001: Pure Rust (no Mochi dependency)
- ADR-027: Single-language Rust (Go control plane replaced)
- ADR-022: fjall as storage backend (pure Rust, no RocksDB; redb removed at rev-7)

### Encryption
- ADR-002: Two-layer encryption model (system DEK + tenant KEK)
- ADR-003: HKDF-based DEK derivation (not per-chunk storage)
- ADR-011: Crypto-shred cache invalidation TTL
- ADR-028: External tenant KMS providers (Vault, KMIP, AWS KMS, PKCS#11)
- ADR-044: Convergent encryption for content-addressed dedup

### Consensus and replication
- ADR-007: System key manager HA via Raft
- ADR-026: Per-shard Raft groups on fabric (Strategy A)
- ADR-009: Audit log sharding and GC
- ADR-033: Initial shard topology and ratio-floor splits
- ADR-034: Shard merge mechanism
- ADR-036: LogOps trait — shard management and consumer watermarks
- ADR-041: Raft transport — shard multiplexing on a single node port
- ADR-046: Write coalescing — batched Raft commit (rejected after measurement)
- ADR-047: Decoupled write acknowledgment — quorum-durable intent + async Raft ordering

### Storage
- ADR-005: Erasure coding and chunk durability
- ADR-006: Inline data threshold
- ADR-029: Raw block device allocator
- ADR-030: Dynamic small-file placement
- ADR-040: Persistent metadata stores (CompositionStore, ViewStore)
- ADR-045: Tiered namespaces, per-class quotas, and placement steering
- ADR-048: Slab-EC compactor
- ADR-049: Cluster-side device inventory and per-tier metadata placement
- ADR-050: Device lifecycle state and chunk accounting for safe removal
- ADR-051: Chunk to namespace attribution for retention holds
- ADR-057: Audit emission at the enforcement points, and an operator alerting seam

### Protocols and access
- ADR-058: S3 access keys
- ADR-059: Identities and rights inside a tenant
- ADR-060: Read pins
- ADR-008: Native client fabric discovery
- ADR-013: POSIX semantics scope
- ADR-014: S3 API compatibility scope
- ADR-019: Gateway deployment model
- ADR-023: Protocol RFC compliance scope
- ADR-032: Async GatewayOps
- ADR-038: pNFS layout and DS subprotocol
- ADR-039: Flexible Files mirror-list encoding
- ADR-042: Native gateway data service (gRPC, TCP-framed, CXI)
- ADR-056: The sealed link (sealed content over a link without TLS)

### Operations
- ADR-015: Observability contract
- ADR-016: Backup and disaster recovery
- ADR-024: Device management and capacity thresholds
- ADR-025: Storage administration API
- ADR-035: Node lifecycle and drain protocol

### Advisory
- ADR-020: Workflow advisory and client telemetry
- ADR-021: Workflow advisory architecture

### Client
- ADR-031: Client-side cache

### Testing and formal verification
- ADR-037: Test infrastructure — Raft harness and subsystem trait boundaries
- [Formal Verification (Lean 4)](../architecture/formal-verification.md): 24 in-place Anneal MIR units (153 production functions) + 14 Lean 4 protocol modules (93 replayed theorems); 202 of the 211 invariants are named by some `.lean` file, which counts attribution, not enforcement

### Build and packaging
- ADR-043: System library FFI policy (libfuse 3.x adoption rules)
