# Raft Consensus

Kiseki uses Raft to order and replicate deltas within each shard
(ADR-026), on openraft.

Raft is how clause (O) of [The Correctness Theorem](theorem.md) is
constructed: one append-only log per shard, with no split-brain. Under
ADR-047 it is **not** the acknowledgement point for S3, object and
native writes. Those are acknowledged once their intent is
quorum-durable, and Raft incorporates the intent afterwards (I-L2).

---

## Raft groups

Each shard runs an independent Raft group (ADR-026, Strategy A). This
gives:

- **Independent scaling**: shard count grows with data volume and
  throughput (I-L6, I-L10, I-L11).
- **Isolated failure domains**: quorum loss in one shard does not affect
  the others.
- **No cross-shard coordination**: cross-shard rename returns EXDEV
  (I-L8); cross-shard operations cannot be atomic (theorem C6).

Shards are single-tenant, so a Raft group never mixes tenants' deltas
([domain model](https://github.com/witlox/kiseki/blob/main/specs/domain-model.md)).
A shard's group has three voters, no two on the same node (ADR-026).

Other Raft groups:

| Group | Holds | Source |
|---|---|---|
| Control plane | Control-plane log `L_cp`: shard map, tenants, namespaces, policy, node and device lifecycle | theorem D5b, I-L15, ADR-027 |
| System key manager | System master keys, one per epoch | ADR-007, I-K12 |
| Internal tenant KEK store | Tenant KEKs for the Kiseki-Internal provider, separate from the master keys | ADR-028, I-K19 |
| Audit shards | Per-tenant and system audit logs | ADR-009 |

(O) and (D) apply to the control-plane log as to every shard log
(theorem D5b).

All shard groups on a node share **one listener**, multiplexed by shard
(ADR-041). Every Raft RPC carries its target shard ID, the listener
routes it to the right group, and split or merge registers groups on
the existing port. Multiplexing is transport only: election, log
replication and snapshots are unchanged.

---

## Raft carries metadata, not chunk bytes

Raft replicates deltas: headers plus tenant-encrypted payloads, and
inline content below the shard's threshold (ADR-030). It also replicates
the cluster chunk state, the per-chunk refcount and placement record.
Chunk ciphertext travels over the chunk fabric and never rides Raft
(ADR-026). Data durability comes from EC or replication; Raft gives
order (I-L2).

---

## Intents and incorporation (ADR-047)

Between acknowledgement and Raft, a write lives in the shard's
**intent set** (theorem D2b): its delta intent is durable on `min_acks`
replicas of a per-shard intent store, alongside the Raft log. `min_acks`
is a majority of the shard's voters.

- **Committer.** The shard leader gathers pending intents and computes a
  stability watermark from a majority of replicas' low-water marks
  (ADR-047 §3, Rev-2 F-1). It appends every intent at or below the
  watermark to the Raft log in perspective-sequence order, then commits
  and applies it. Apply makes the write visible.
- **Recovery.** A new leader runs an intent-recovery gather (a quorum
  read of the intent store) and re-derives the watermark **before** it
  resumes apply (ADR-047 §4, Rev-2 O2). Its quorum overlaps every
  acknowledged intent's quorum.
- **Idempotence.** An intent whose sequence the log already holds is
  dropped, not re-applied. A client retry, which arrives with a new
  sequence, is recognised by its idempotency key (ADR-047 §5, Rev-2 F-2;
  I-L16).
- **Retirement.** No shard is retired. A shard that is merged into another
  one is empty and stays open; its voters stop taking intents before the
  cut, and what is settled goes to the other shard. No intent outlives its shard
  (theorem (T); I-L16).

POSIX surfaces apply synchronously, so their writes are never in the
intent set when acknowledged (theorem D5).

---

## Persistent log

Each voter persists its Raft log entries, vote and snapshot metadata in
the node's embedded storage engine (ADR-022). The log is part of the
shard's truth, so it is held to the quorum standard (clause (D)). Its
durability follows the same per-tier flush-window rule as every other
store: no store may hold acknowledged but unflushed data older than its
tier's declared window (theorem Ax-F F4; I-L5).

The shard-log state machine is in memory. Each snapshot openraft builds
or installs is written to `raft/shard-<id>.snapshot` before openraft may
purge the log behind it, and a restart restores from that file before
it replays the retained log (#372).

Inline content is offloaded on apply to the per-node small-object store;
the in-memory state machine keeps no inline content after apply
(I-SF5).

---

## Snapshot transfer

When a follower falls behind or a new voter joins, the leader sends a
snapshot. A snapshot must let the receiver reconstruct the shard's
truth:

1. the **shard base**, the materialized state below the GC boundary
   (theorem D4);
2. the retained deltas above it;
3. for shards with inline data, the entries of the small-object store
   (I-SF5).

The GC boundary may advance only when the base for it is quorum-durable
**and** obtainable by any replica that joins the shard (I-L4). A
consumer that finds itself behind the boundary restarts from the base;
a halt that cannot clear is a durability violation, not a state to
operate in (theorem C4, C5). ADR-040 §D6.2 names the base transfer.

---

## Transport and security

Raft runs on the data fabric (ADR-026). A management network is
optional. The transport is TCP with TLS, and each node has one
multiplexed listener (ADR-041), whose peer identity is bound at the TLS
handshake. Every link carrying tenant data is authenticated and
encrypted (theorem Ax-C), no plaintext payload crosses the wire between
Kiseki components (I-K2), and data-fabric authentication is mTLS under
the cluster CA (I-Auth1, I-K13).

> **Implementation note (unverified against code).** The shipped Raft
> transport has been reported as plaintext and unauthenticated; see
> [escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md)
> #3. Until it is closed, do not expose Raft ports to untrusted networks.

### Election storm mitigation (ADR-026)

A correlated failure, such as rack power loss, triggers simultaneous
elections for every group on the affected nodes. The mitigations are
randomized election timeouts, staggered group startup on node restart,
and a preference for re-electing a recovering leader.

---

## Membership changes

Membership changes follow I-SF3, I-N2–I-N5 and ADR-035:

1. **Add voter.** A new node joins as a learner, catches up to the
   leader's committed index, and only then is promoted to voter (I-SF3).
2. **Remove voter.** The old voter stays in the membership until its
   replacement is promoted. No shard operates below RF=3 at any
   intermediate step of a drain (I-N3).
3. **Drain.** A draining node takes no new leaderships and transfers
   leadership off every shard it leads before eviction (I-N2). A drain
   that could not keep every shard at RF is refused at submission
   (I-N4). The node is evicted only after every replacement is caught up
   and promoted (I-N5).
4. **Recovery under a membership change.** An election concurrent with
   a membership change gathers intents from the intersection of the old
   and new configuration quorums, and applies nothing until the
   configuration is stable (ADR-047 Rev-2 O2).

How many shards change voters for a drain at a time is capped (I-SF4); a rate limit per shard
is not built, because no placement happens by itself.

---

## Shard lifecycle

| Event | Rule |
|---|---|
| Create | A namespace is created with an initial shard topology; leaders are placed best-effort round-robin (I-L10, I-L12, ADR-033) |
| Split | Mandatory when a shard exceeds its ceiling (I-L6) or the ratio floor would be violated (I-L11). Each child starts with the parent's state restricted to its range; no write of a key that moves is acknowledged between the cut and the map change (I-L17, ADR-033 §3a) |
| Merge | An operator merges two adjacent shards: the upper one takes the keys of the lower one, and no acknowledged write is lost (I-L14, ADR-034 §2a). The trigger for underused shards (I-L13) is not built |
| Maintenance | Shard set read-only; writes rejected with a retriable error; no new split, merge or GC triggers fire (I-O6) |
| Compaction | Header-only; tenant-encrypted payloads are carried opaquely (I-L7, I-O2, I-O5) |
| GC | Only after every consumer, including the audit log and unexpired pins, has passed the delta (a member unreachable for `KISEKI_PRUNE_MEMBER_WAIT_S`, 24 h by default, is not waited for), **and** the shard base is quorum-durable and obtainable by a joining replica (I-L4, I-A4, I-V4; clause (I)). Matching small-object entries are deleted (I-SF6) |
| Retire | After split or merge, only with an empty intent set (I-L16) |

A split or merge changes no state: every key reads the same before and
after (theorem (T), topology line). A split does not block writes to the
existing shard (I-O1).

### What ships (read from the code, 2026-12-16)

The specified machines are in `specs/architecture/data-models/`
(`ShardState`, `LogCommandSet`, `NodeState`, `HydratorState`). The code
differs; see `specs/escalations/2026-12-16-state-machines-spec-and-code-disagree.md`,
#373 and #374.

| Shard state | Entered in production by |
|---|---|
| Healthy | creation; end of a split |
| Splitting | `split_shard`, with no busy or Maintenance check and no rollback on failure |
| Maintenance | `SetMaintenance` (an overlay flag on Raft shards) |
| Retiring, Merging, Election, QuorumLost | never; a shard that is merged away is `Splitting` until it is empty |

Replicated command sets:

| Group | Commands |
|---|---|
| Shard log | `AppendDelta`, `ChunkAndDelta`, `IncorporateIntent(s)`, `Increment/DecrementChunkRefcount`, `SetMaintenance`, `AdvanceWatermark`, `SetShardState`, `UpdateShardRange`, `SetShardConfig` |
| Control plane | `CreateNamespace`, `PrepareSplit`, `RecordSplit`, `AbandonSplit`, `PrepareMerge`, `RecordMerge`, `AbandonMerge`, `UpsertNodeInventory`, `SetPlacementPolicy`, `SetWorkloadParams`, `SetNodeDraining` (ADR-035 §2, #342), `CreateOrganization` (ADR-025), and the other settings of the cluster and of its tenants |
| System keys and tenant KEKs | one `KeyCommand` type for both groups: `CreateEpoch`, `RotateToEpoch` (no writer), `MarkMigrationComplete`, `CreateTenant`, `RotateTenantKek`, `ShredTenant` |
| Audit | `AppendEvent`, `AppendEventAt` — the state machine exists but the server does not run it; the audit log is in memory |

A shard-log snapshot carries the shard's range, state and config (#373)
and its chunk rows and parked refcount decrements (#372). A hydrator that halts on a pruned log pulls
the shard base from another voter over the Raft aux channel and clears
its halt with the install (ADR-040 §D6.2, rev 6). A halt for any other
reason still clears only by wiping the node's composition store; there
is no per-shard operator clear.

---

## Consistency guarantees

| Scope | Guarantee | Mechanism |
|---|---|---|
| Intra-shard | Total order (I-L1) | Raft sequence numbers (I-T7) |
| Cross-shard | Causal ordering only | HLC (I-T5, I-T7) |
| Cross-site | Eventual consistency | Async federation replication (I-CS3) |
| Writes: durability | An acknowledged write is not lost (I-CS1, I-L2) | Quorum-durable intent and chunks before ack (ADR-047) |
| Writes: order | One order per shard, no split-brain (I-L1) | Raft incorporates intents in perspective-sequence order |
| Reads | POSIX: close-to-open. S3, object, native: bounded staleness (I-CS2, I-K9) | Synchronous apply on POSIX surfaces; view watermark elsewhere |

These rows are clauses (O), (D) and (R) of
[The Correctness Theorem](theorem.md). (D)'s failure model is the
theorem's Ax-F, which excludes whole-cluster correlated power loss
inside the flush window (F4).

---

## Formal verification

The protocol models in `verification/protocols/` include decoupled
quorum durability (`DecoupledAckRaft.lean`) and out-of-order refcount
convergence (`ChunkRefcountConvergence.lean`). Bridges in
`verification/theorem/` relate the protocol models to the theorem's
lemmas. No protocol model is bound to production code. See
[Formal Verification (Lean 4)](formal-verification.md).
