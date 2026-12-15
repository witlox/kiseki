# Data Flow

This page describes the write, read, inline, and cross-node data paths
through the Kiseki system.

For the layers *below* this one — the storage engine, filesystem
journal, block layer and device, and every point at which something
calls `fsync` — see [Write Durability Stack](write-durability-stack.md).

The durability and read guarantees these paths must meet are clauses
(D) and (R) of [The Correctness Theorem](theorem.md). An acknowledged
write is in the shard's intent set or its log (D2b, clause D); a read
returns a projection of a durable prefix (clause R).

---

## Write path

```
┌──────────┐    plaintext     ┌──────────────────┐
│  Client  │ ──────────────► │     Gateway       │
│          │                 │                   │
└──────────┘                 └────────┬──────────┘
                                      │ 1. Split into chunks
                                      │ 2. Chunk ID from plaintext;
                                      │    encrypt with system DEK
                                      ▼
                             ┌──────────────────┐
                             │   Composition    │
                             │                  │
                             │ 3. Record chunk  │
                             │    references    │
                             │ 4. Build delta   │
                             └───────┬──────────┘
                                     │
                            ┌────────┴────────┐
                            ▼                 ▼
                   ┌──────────────┐   ┌──────────────┐
                   │ Intent store │   │ Chunk Storage │
                   │              │   │               │
                   │ 5. Intent    │   │ 5. Write      │
                   │    durable   │   │    encrypted  │
                   │    on quorum │   │    chunk; EC  │
                   │      ↓       │   │    across     │
                   │ 7. Raft      │   │    pool       │
                   │    orders it │   │               │
                   └──────────────┘   └──────────────┘
                     6. Ack (after both halves of 5)
```

### Step-by-step

1. **Chunking**: The gateway cuts each write payload into fixed-size
   pieces of `MAX_PLAINTEXT_PER_CHUNK` (64 MiB, `mem_gateway.rs:75`); a
   smaller payload is a single chunk. Content-defined chunking with Rabin fingerprinting is
   specified (`specs/ubiquitous-language.md`, ADR-005) but not built.

2. **Chunk ID and encryption**: Each chunk gets a content-addressed ID
   — BLAKE3 of the plaintext by default, a keyed BLAKE3 hash when the
   tenant opts out of cross-tenant dedup, or SHA-256 / HMAC-SHA256 with
   `KISEKI_CHUNK_HASH=sha256` (ADR-044 rev 2). The chunk is encrypted
   with a system DEK derived from the chunk ID (ADR-003, ADR-044).
   Encryption happens in the gateway for every client on the shipped
   system: S3/NFS clients send plaintext to it (over TLS only when the
   server's TLS variables are set), and the FUSE client does too, over
   plaintext TCP. Client-side encryption (domain model §6) is specified,
   not built.

3. **Compose**: The composition layer records chunk references and
   constructs a delta describing the mutation (create, update, delete).

4. **Route**: The delta is routed to the owning shard (ADR-033).

5. **Make durable**: Encrypted chunks are written to affinity pool
   devices with erasure coding (or N-copy replication, per pool policy),
   and the delta's intent is written to the intent store on a quorum
   (`min_acks`) of the shard's replicas with a perspective sequence
   (ADR-047).

6. **Ack**: For S3, object and native writes the client is acknowledged
   once the chunks are durable (I-L5) and the intent is quorum-durable
   (I-L2) — **before** Raft orders the delta. POSIX surfaces apply
   synchronously (ADR-047 Rev-2 F-3).

7. **Incorporation**: Raft incorporates the intent into the shard log
   in perspective-sequence order, after which it becomes visible to
   readers. Between 6 and 7 the write lives in the intent set (theorem
   D2b).

NFSv4 departs from this: WRITE replies `FILE_SYNC` while buffering in
memory, and data is flushed only on CLOSE
([escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md) #2).

---

## Read path

```
┌──────────┐                 ┌──────────────────┐
│  Client  │ ◄────────────── │     Gateway       │
│          │   plaintext     │                   │
└──────────┘                └────────┬──────────┘
                                      ▲ 5. Decrypt
                                      │
                             ┌────────┴──────────┐
                             │   View Lookup     │
                             │                   │
                             │ 1. Resolve path   │
                             │    to composition │
                             │ 2. Get chunk list │
                             └────────┬──────────┘
                                      │
                                      ▼
                             ┌──────────────────┐
                             │  Chunk Storage   │
                             │                  │
                             │ 3. Read chunks   │
                             │    from device   │
                             │ 4. EC decode if  │
                             │    degraded      │
                             └──────────────────┘
```

### Step-by-step

1. **View lookup**: The gateway queries a materialized view to resolve a
   path (POSIX) or key (S3) to a composition and its chunk list. The
   view is a projection of a prefix of the shard's truth (I-V2; theorem
   clause R): POSIX surfaces see every write whose close or fsync
   completed first; S3 and native reads may be bounded-stale (I-CS2).

2. **Chunk read**: Encrypted chunks are read from the storage devices.
   If a device is degraded, EC parity reconstructs the missing data.

3. **Decrypt**: The gateway derives the system DEK, then decrypts the
   chunk data with AES-256-GCM. ADR-042 §10 makes server-side decryption
   (`ServerOnly`) the default and specifies an opt-in `TrustedCompute`
   mode that returns sealed envelopes for the client to decrypt.

4. **Return**: Plaintext is returned to the client.

---

## Inline path (ADR-030)

Small files below the configurable inline threshold bypass chunk storage
entirely:

```
Client ──► Composition ──► Log (Raft)
                             │
                             ▼
                    Delta with inline payload
                             │
                             ▼
                    Raft replication to voters
                             │
                             ▼
                    State machine apply:
                    store in small/objects/ (fjall)
```

**Threshold computation**: The inline threshold for a shard is the minimum
affordable threshold across all nodes hosting that shard's voter set:

```
clamp(min(voter_budgets) / file_count_estimate, INLINE_FLOOR, INLINE_CEILING)
```

**Key invariants**:
- I-L9: Inlined payloads are immutable after write; threshold changes
  apply prospectively only
- I-SF5: Inline content is offloaded to the small-object store (fjall at
  `<data_dir>/small/objects/`, or the ADR-049 pointer-resolved
  `<mount>/kiseki/small-object/`) on state machine apply; snapshots
  include inline content from that store
- I-SF7: Per-shard Raft inline throughput capped at `KISEKI_RAFT_INLINE_MBPS`
  (default 10 MB/s)

---

## Cross-node data paths

### Raft replication

Each shard runs an independent Raft group (ADR-026). The leader replicates
log entries (deltas) to followers via the Raft RPC transport. **The Raft
transport is plaintext, unauthenticated TCP** — TLS is not plumbed into
`kiseki-log`'s transport (`raft_shard_store.rs:454`;
[escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md) #3).
Do not expose Raft ports to untrusted networks.

```
Leader ──► Follower 1 (AppendEntries)
       ──► Follower 2 (AppendEntries)
       ──► Follower 3 (AppendEntries)
```

Committed entries are persisted in `FjallRaftLogStore` on each voter.

### Snapshot transfer

When a follower is too far behind or a new voter joins, the leader sends
a snapshot: the state machine serialized with postcard as one in-memory
blob, sent over the Raft transport connection.

For shards with inline data, the snapshot includes all entries from the
small-object store (I-SF5).

The snapshot carries the retained deltas, not the shard base. On a shard
whose deltas have been pruned, a newly joining node cannot obtain the
composition store, and its hydrator halts permanently
([escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-14-a-node-joining-a-pruned-shard-halts-permanently.md),
open; the construction is ADR-040 §D6.2, not built).

### Chunk replication and EC

Chunks are placed across distinct physical devices within a pool using
deterministic hashing (CRUSH-like). No two EC fragments of the same chunk
reside on the same device (I-D4).

Device failure triggers automatic repair from EC parity or replicas (I-D1,
specified; its production trigger was not traced for this page).
Removing a device is **not** safe today: `RemoveDevice` can delete a
device that still holds live chunks (I-D5;
[escalation 2026-12-11](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-11-proven-rules-not-enforced.md)
B1; ADR-050 accepted, not built).

### Federation

Federated sites replicate data asynchronously. Only ciphertext is
replicated -- no key material in the replication stream (I-CS3). All
federated sites for a tenant connect to the same tenant KMS.
