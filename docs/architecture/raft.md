# Raft Consensus

Kiseki uses Raft for ordering and replicating deltas within each shard.
The implementation is based on openraft 0.10 (`0.10.0-alpha.21`) with a
custom TCP transport and fjall-backed persistent storage.

Raft is how clause (O) of [The Correctness Theorem](theorem.md) — one
append-only log per shard, no split-brain — is constructed. Under
ADR-047 it is **not** the acknowledgement point for S3, object and
native writes: those are acknowledged once their intent is
quorum-durable, and Raft incorporates the intent afterwards.

> **Security warning.** The Raft transport is plaintext,
> unauthenticated TCP. Do not expose Raft ports to untrusted networks.
> See [Transport and security](#transport-and-security).

---

## Per-shard Raft groups

Each shard runs an independent Raft group (ADR-026, Strategy A). This
provides:

- **Independent scaling**: shard count grows with data volume and throughput
- **Isolated failure domains**: quorum loss in one shard does not affect
  others
- **No cross-shard coordination**: cross-shard rename returns EXDEV (I-L8)

ADR-007 specifies a Raft group for the system key manager, and ADR-009
one per audit-log shard. Both exist as code (`OpenRaftKeyStore` in
`kiseki-keymanager`, an openraft store in `kiseki-audit`) but **neither
is wired into the server**: it runs a per-node `PersistentKeyStore` and
an in-memory `AuditLog`
([escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md)
#4, #5).

All shard groups (plus the control-plane group, `OpenRaftControlStore`) share **one TCP listener
per node** via the multiplexed transport defined in ADR-041 — every
Raft RPC carries the target shard id, the listener routes to the
right openraft handle, and split/merge re-registers the group on the
existing port without binding a new one.

---

## openraft integration

The `kiseki-raft` crate defines `KisekiTypeConfig` used by all Raft groups:

- **Node identity**: `u64` node IDs
- **Async runtime**: tokio
- **Log store**: `FjallRaftLogStore` (persistent) or `MemLogStore` (testing)
- **Entry format**: customized per context (log deltas, key manager ops,
  audit events)

Each context (log, key manager, audit) defines its own request (`D`) and
response (`R`) types while sharing the node identity, entry format, and
async runtime configuration.

---

## Persistent log: FjallRaftLogStore

Raft log entries are persisted using `fjall` ([ADR-022](../decisions/adr/022-storage-backend.md)
rev-3), a pure-Rust embedded LSM key-value store. The
`FjallRaftLogStore` (`kiseki-raft::fjall_raft_log_store`) provides:

- Durable append and truncation of log entries
- Vote persistence (current term, voted-for)
- Snapshot metadata storage
- Crash-safe operations: writes commit through fjall's journal with
  `PersistMode::SyncAll`, so openraft's `IOFlushed` callback signals
  true durability. The eventual-durability mode
  (`FjallLogStore::with_eventual_durability`) relaxes this to
  `PersistMode::Buffer` plus a periodic or coalesced fsync.

For shards with inline data (ADR-030), the state machine offloads inline
content to the small-object store on apply — a fjall database at
`<data_dir>/small/objects/`, or at the ADR-049 pointer-resolved
`<mount>/kiseki/small-object/` when a tier pointer is present. The
in-memory state machine does not hold inline content after apply
(I-SF5).

---

## Snapshot transfer

When a follower falls behind or a new voter joins the group, the leader
sends a snapshot:

1. Leader serializes the state machine with postcard into one in-memory
   blob (`state_machine.rs` `snapshot_bytes`); there is no chunked or
   streaming path
2. For shards with inline data, the snapshot includes all entries from
   the small-object store
3. The blob is sent over the Raft transport connection
4. The follower installs the snapshot and resumes normal replication

The snapshot carries the **retained** deltas: pruning drains them from
the same `Vec` the snapshot serializes. It does not carry the shard base
(the composition store), so on a pruned shard a newly joining node
cannot reconstruct the composition index, and its hydrator halts
permanently. This is open
([escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-14-a-node-joining-a-pruned-shard-halts-permanently.md));
the construction is ADR-040 §D6.2, not built.

---

## Transport and security

Raft RPCs use a custom TCP transport (`kiseki-raft::tcp_transport`,
postcard-framed). It has a TLS-capable API (`with_tls`, an optional
`rustls` config on the listener), but **no Raft group in the server
uses it**:

- Data shards: `TcpNetworkFactory::new(shard_id)` and
  `RaftRpcListener::new(addr, None)`; `raft_shard_store.rs:454` states
  "TLS is not plumbed into kiseki-log's transport yet (the Raft network
  uses plaintext `TcpNetworkFactory::new`)".
- The key-manager and audit Raft stores are built the same way, with no
  TLS (and are not wired into the server — see above).

So Raft traffic is **plaintext and unauthenticated**: any host that can
reach the port can speak Raft. I-Auth1 / I-K13 (mTLS on the data fabric)
and I-K2 (no plaintext between components) are specified, not enforced
here
([escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md)
#3). The transport runs on the data fabric (not the management
network); connection pooling is managed by the transport layer.

The Raft transport address is configured via `KISEKI_RAFT_ADDR`.

---

## Dynamic membership changes

The specified protocol (I-SF3, I-N3, ADR-035):

1. **Add voter**: new node starts as learner, catches up to committed
   index, then promoted to voter
2. **Remove voter**: validated that removal does not break quorum
3. **Shard migration**: target node must fully catch up (learner state
   matches leader's committed index) before old voter is removed (I-SF3)

**Not enforced.** Drain promotes a learner with no catch-up wait:
`node_lifecycle.rs` calls `add_learner(replacement)` and then
immediately `replace_voter(target, replacement)`, so an empty learner can
count toward quorum
([escalation 2026-12-11](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-11-proven-rules-not-enforced.md)
B4). `validate_membership_change` and `can_remove_safely` in
`kiseki-raft/src/membership.rs` have no production caller; the proven
`can_promote_caught_up_learner` gate in `node_drain_kernel.rs` is
likewise not called on this path.

---

## Shard lifecycle

| Event | Description |
|---|---|
| Create | New shard created when a namespace is created |
| Split | Mandatory split when shard exceeds ceiling (I-L6): delta count, byte size, or throughput |
| Maintenance | Shard set to read-only; writes rejected with retriable error (I-O6) |
| Compaction | Header-only merge; tenant-encrypted payloads carried opaquely (I-O2) |
| GC | Specified (I-L4): delta GC only after all consumers advance past the delta **and** the shard base is quorum-durable and obtainable by a joining replica. Shipped pruning does not meet the second condition, and the view stream processor registers no log watermark, so the GC boundary ignores it ([escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-14-a-node-joining-a-pruned-shard-halts-permanently.md)) |

Shard splits do not block writes to the existing shard during the split
operation (I-O1).

---

## Consistency guarantees

| Scope | Guarantee | Mechanism |
|---|---|---|
| Intra-shard | Total order | Raft sequence numbers |
| Cross-shard | Causal ordering | HLC (Hybrid Logical Clock) |
| Cross-site | Eventual consistency | Async replication via federation |
| Writes — durability | Acked write is not lost (I-CS1, I-L2) | Quorum-durable intent before ack (ADR-047); POSIX surfaces apply synchronously |
| Writes — order | One order per shard, no split-brain (I-L1) | Raft incorporates intents in perspective-sequence order |
| Reads | Bounded staleness | Per view descriptor, subject to compliance floor (I-CS2) |

These rows are clauses (O), (D) and (R) of
[The Correctness Theorem](theorem.md); (D)'s failure model is the
theorem's Ax-F, which excludes whole-cluster correlated power loss
inside the flush window (F4).

---

## Formal verification

Two kinds of proof touch this page, and neither is enforcement:

- **Kernel functions** proven against their compiled MIR — shard state
  admission and multi-consumer GC watermarks (`I-L4`, `I-O6`;
  `inplace_log_shard_kernel`), split/merge triggers (`I-L6`,
  `I-L10..15`; `inplace_shard_topology_kernel`,
  `inplace_split_merge_kernel`), and the RF-floor drain gate and
  caught-up learner promotion (`I-N3`, `I-N5`, `I-SF3`;
  `inplace_node_drain_kernel`). A proven kernel is enforcement only
  where production calls it; the learner-promotion gate has no
  production caller (see above).
- **Protocol models** in `verification/protocols/` — decoupled quorum
  durability (`DecoupledAckRaft.lean`: `ADR-047`, `I-L2`, `I-L5`) and
  out-of-order refcount convergence (`ChunkRefcountConvergence.lean`:
  `I-C2`). These prove statements over abstract models that are bound to
  no production code.

See [Formal Verification (Lean 4)](formal-verification.md).
