# Summary

[Introduction](README.md)

# Install

- [Try It on One Machine](install/try-it.md)
- [Plan a Cluster](install/planning.md)
- [Certificates and Roles](install/certificates.md)
- [Keyservers](install/keyservers.md)
- [Storage Nodes](install/storage-nodes.md)
- [First Tenant, Bucket and Rights](install/first-tenant.md)

# Connect Clients

- [S3](clients/s3.md)
- [NFS](clients/nfs.md)
- [FUSE Mount](clients/fuse-mount.md)
- [Client Cache and Staging](clients/client-cache.md)
- [Python and C](clients/python-and-c.md)

# Operate

- [Monitoring and Alerts](operate/monitoring.md)
- [Web page](operate/dashboard.md)
- [Nodes](operate/nodes.md)
- [Disks and Pools](operate/disks.md)
- [Shards](operate/shards.md)
- [Maintenance and Limits](operate/maintenance-and-limits.md)
- [Upgrades](operate/upgrades.md)
- [Backup](operate/backup.md)
- [Durability](operate/durability.md)
- [Tuning](operate/tuning.md)
- [Troubleshooting](operate/troubleshooting.md)

# Secure

- [Security Model](secure/model.md)
- [Authentication](secure/authentication.md)
- [Identities and Rights in a Tenant](secure/identities-and-rights.md)
- [Tenant Isolation](secure/tenant-isolation.md)
- [Keys](secure/keys.md)
- [A Tenant's Own Key](secure/tenants-own-key.md)
- [Retention and Deleting a Tenant](secure/retention-and-shred.md)
- [Audit Records](secure/audit.md)

# Develop

- [Build and Test](develop/build-and-test.md)
- [gRPC Services](develop/grpc.md)
- [Architecture](architecture/overview.md)
  - [Bounded Contexts](architecture/bounded-contexts.md)
  - [The Correctness Theorem](architecture/theorem.md)
  - [Data Flow](architecture/data-flow.md)
  - [Write Durability](architecture/write-durability.md)
  - [Encryption Model](architecture/encryption.md)
  - [Raft Consensus](architecture/raft.md)
  - [Transport Layer](architecture/transports.md)
  - [Client-Side Cache (ADR-031)](architecture/client-cache.md)
  - [Formal Verification (Lean 4)](architecture/formal-verification.md)
  - [Write Durability Stack (operational)](architecture/write-durability-stack.md)

# Performance

- [Performance Benchmarks](performance/README.md)
- [Theoretical Ceiling](performance/theoretical-ceiling.md)
- [Performance Targets](performance/targets.md)

# Reference

- [Settings](reference/settings.md)
- [Command Line](reference/cli.md)
- [REST and Admin API](reference/rest.md)
- [Release Notes](reference/release-notes.md)

# Decisions

- [Architecture Decision Records](decisions/index.md)
  - [ADR-001: Pure Rust, No Mochi](decisions/adr/001-pure-rust-no-mochi.md)
  - [ADR-002: Two-Layer Encryption](decisions/adr/002-two-layer-encryption-model-c.md)
  - [ADR-003: System DEK Derivation](decisions/adr/003-system-dek-derivation.md)
  - [ADR-004: Schema Versioning](decisions/adr/004-schema-versioning-and-upgrade.md)
  - [ADR-005: EC and Chunk Durability](decisions/adr/005-ec-and-chunk-durability.md)
  - [ADR-006: Inline Data Threshold](decisions/adr/006-inline-data-threshold.md)
  - [ADR-007: System Key Manager HA](decisions/adr/007-system-key-manager-ha.md)
  - [ADR-008: Native Client Discovery](decisions/adr/008-native-client-discovery.md)
  - [ADR-009: Audit Log Sharding](decisions/adr/009-audit-log-sharding.md)
  - [ADR-010: Retention Hold Enforcement](decisions/adr/010-retention-hold-enforcement.md)
  - [ADR-011: Crypto-Shred Cache TTL](decisions/adr/011-crypto-shred-cache-ttl.md)
  - [ADR-012: Stream Processor Isolation](decisions/adr/012-stream-processor-isolation.md)
  - [ADR-013: POSIX Semantics Scope](decisions/adr/013-posix-semantics-scope.md)
  - [ADR-014: S3 API Scope](decisions/adr/014-s3-api-scope.md)
  - [ADR-015: Observability](decisions/adr/015-observability.md)
  - [ADR-016: Backup and DR](decisions/adr/016-backup-and-dr.md)
  - [ADR-017: Dedup Refcount Access Control](decisions/adr/017-dedup-refcount-access-control.md)
  - [ADR-018: Runtime Integrity Monitor](decisions/adr/018-runtime-integrity-monitor.md)
  - [ADR-019: Gateway Deployment Model](decisions/adr/019-gateway-deployment-model.md)
  - [ADR-020: Workflow Advisory](decisions/adr/020-workflow-advisory.md)
  - [ADR-021: Advisory Architecture](decisions/adr/021-advisory-architecture.md)
  - [ADR-022: Storage Backend fjall](decisions/adr/022-storage-backend.md)
  - [ADR-023: Protocol RFC Compliance](decisions/adr/023-protocol-rfc-compliance.md)
  - [ADR-024: Device Management](decisions/adr/024-device-management-and-capacity.md)
  - [ADR-025: Storage Admin API](decisions/adr/025-storage-admin-api.md)
  - [ADR-026: Raft Topology](decisions/adr/026-raft-topology.md)
  - [ADR-027: Single-Language Rust](decisions/adr/027-single-language-rust-only.md)
  - [ADR-028: External KMS Providers](decisions/adr/028-external-tenant-kms-providers.md)
  - [ADR-029: Raw Block Allocator](decisions/adr/029-raw-block-device-allocator.md)
  - [ADR-030: Small-File Placement](decisions/adr/030-dynamic-small-file-placement.md)
  - [ADR-031: Client-Side Cache](decisions/adr/031-client-side-cache.md)
  - [ADR-032: Async GatewayOps](decisions/adr/032-async-gateway-ops.md)
  - [ADR-033: Initial Shard Topology](decisions/adr/033-initial-shard-topology.md)
  - [ADR-034: Shard Merge Mechanism](decisions/adr/034-shard-merge.md)
  - [ADR-035: Node Lifecycle and Drain](decisions/adr/035-node-lifecycle-drain.md)
  - [ADR-036: LogOps Shard Management](decisions/adr/036-logops-shard-management.md)
  - [ADR-037: Test Infrastructure](decisions/adr/037-test-infrastructure.md)
  - [ADR-038: pNFS Layout and DS Subprotocol](decisions/adr/038-pnfs-layout-and-ds-subprotocol.md)
  - [ADR-039: Flex Files Mirror-List Encoding](decisions/adr/039-flex-files-mirror-list-encoding.md)
  - [ADR-040: Persistent Metadata Stores](decisions/adr/040-persistent-metadata-stores.md)
  - [ADR-041: Raft Transport — Shard Multiplexing](decisions/adr/041-raft-transport-shard-multiplexing.md)
  - [ADR-042: Native Gateway Data Service](decisions/adr/042-native-gateway-data-service.md)
  - [ADR-043: System Library FFI Policy](decisions/adr/043-system-library-ffi.md)
  - [ADR-044: Convergent Encryption for Dedup](decisions/adr/044-convergent-encryption-for-dedup.md)
  - [ADR-045: Tiered Namespaces & Per-Class Quotas](decisions/adr/045-tiered-namespaces-and-per-class-quotas.md)
  - [ADR-046: Write Coalescing (Rejected)](decisions/adr/046-write-coalescing-batched-commit.md)
  - [ADR-047: Decoupled Write Acknowledgment](decisions/adr/047-decoupled-write-ack.md)
  - [ADR-048: Slab-EC Compactor](decisions/adr/048-slab-ec-compactor.md)
  - [ADR-049: Cluster Device Inventory & Metadata Placement](decisions/adr/049-cluster-device-inventory-and-metadata-placement.md)
  - [ADR-050: Device Lifecycle State & Safe Removal](decisions/adr/050-device-lifecycle-state-and-safe-removal.md)
  - [ADR-051: Chunk Namespace Attribution for Retention Holds](decisions/adr/051-chunk-namespace-attribution-for-retention-holds.md)
  - [ADR-056: The Sealed Link](decisions/adr/056-sealed-link.md)
  - [ADR-057: Audit Emission & Operator Alerting](decisions/adr/057-audit-emission-and-operator-alerting.md)
  - [ADR-058: S3 Access Keys](decisions/adr/058-s3-access-keys.md)
  - [ADR-059: Identities and Rights Inside a Tenant](decisions/adr/059-identities-and-rights-inside-a-tenant.md)
  - [ADR-060: Read Pins](decisions/adr/060-read-pins.md)

# Background

- [Design Conversation](analysis/design-conversation.md)
- [DeltaFS + Mochi Evaluation](prior-art/deltafs-mochi-evaluation.md)
