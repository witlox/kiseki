# Data Flow

This page describes the write, read, inline and cross-node data paths
through Kiseki, as the specification requires them.

When a write may be acknowledged, and what it must then survive, is on
[Write Durability](write-durability.md). How the current build makes it
durable (storage engine, filesystem journal, block layer and device) is
on the operational page,
[Write Durability Stack](../operations/write-durability-stack.md).

The guarantees these paths must meet are clauses (D) and (R) of
[The Correctness Theorem](theorem.md). An acknowledged write is in the
shard's intent set or its log (D2b, clause D); a read returns a
projection of a durable prefix (clause R).

---

## Write path

```
┌──────────┐    plaintext    ┌───────────────────┐
│  Client  │ ──────────────► │ Gateway           │
│          │   (over TLS)    │                   │
└──────────┘                 └────────┬──────────┘
                                      │ 1. Split into chunks
                                      │ 2. Chunk ID; derive DEK;
                                      │    encrypt
                                      ▼
                             ┌──────────────────┐
                             │   Composition    │
                             │ 3. Chunk refs    │
                             │    + build delta │
                             │ 4. Route to shard│
                             └───────┬──────────┘
                                     │
                            ┌────────┴────────┐
                            ▼                 ▼
                   ┌──────────────┐   ┌───────────────┐
                   │ Chunk Storage│   │ Intent store  │
                   │ 5a. Write    │   │ 5b. Intent    │
                   │  encrypted   │   │  durable on   │
                   │  chunk; EC / │   │  min_acks     │
                   │  replication │   │  replicas     │
                   └──────────────┘   └───────┬───────┘
                     6. Ack (after 5a and 5b) │
                                              ▼
                                     ┌───────────────┐
                                     │ Shard log     │
                                     │ 7. Raft       │
                                     │  incorporates │
                                     │  the intent   │
                                     └───────────────┘
```

### Step by step

1. **Chunking.** Write payloads are cut into variable-size chunks by
   content-defined chunking (Rabin fingerprinting;
   [ubiquitous language](https://github.com/witlox/kiseki/blob/main/specs/ubiquitous-language.md),
   ADR-005).

2. **Chunk ID and encryption.** Each chunk's ID is a per-tenant keyed
   hash of its plaintext by default, or the plain hash for a tenant
   that opts in to cross-tenant dedup (I-K10, I-X2). The hash profile
   is BLAKE3 (keyed BLAKE3 for the per-tenant ID) by default, and
   SHA-256 / HMAC-SHA256 under the FIPS profile (ADR-044 rev 2,
   ADR-003 Rev 2). The chunk's object secret is a convergent keyed hash of
   its plaintext. The DEK is derived, never stored (ADR-003 Rev 2):
   `sys_key = HKDF(system_master_key[epoch], chunk_id)`, then
   `DEK = HKDF(sys_key ‖ object_secret, chunk_id)`. The chunk is sealed
   with AES-256-GCM (I-K7). Plaintext does not cross the wire between
   Kiseki components (I-K2). The server seals every write, for every
   surface, native included; the native client's `crypto_boundary` mode
   changes reads only (ADR-042 §10).

3. **Compose.** The composition layer records the chunk references and
   builds a delta describing the mutation (create, update, delete).
   Each chunk reference carries the tenant's wrapped object secret for
   that chunk; the chunk envelope carries none (ADR-003 Rev 2). The
   delta's payload (names, attributes, inline data) is encrypted under
   its own derived DEK, with a random object secret wrapped in the
   delta's envelope (I-K3, I-L7).

4. **Route.** The delta goes to the shard that owns its `hashed_key`,
   per the namespace shard map (I-L15, ADR-033).

5. **Make durable.**
   - (a) Encrypted chunks are written to devices in the affinity pool,
     with erasure coding or N-copy replication per pool policy (I-C3,
     I-C4). Chunks are durable before the delta that references them
     becomes visible (I-L5).
   - (b) The delta's intent, stamped with an ingress-assigned
     perspective sequence (an HLC triple), is written to the shard's
     intent store on a quorum (`min_acks`) of its replicas (I-L2,
     ADR-047 §1–2). `min_acks` is a majority of the shard's voters
     (theorem D2b).

6. **Ack.** For S3, object and native writes the client is acknowledged
   once 5a and 5b are both quorum-durable, **before** Raft orders the
   delta (I-L2, I-CS1). POSIX surfaces (NFS, FUSE) apply synchronously:
   `close()` returns only once the write is applied, which preserves
   close-to-open (ADR-047 Rev-2 F-3, ADR-013).

7. **Incorporation.** The shard leader appends pending intents into the
   Raft log in perspective-sequence order, up to a stability watermark
   computed from a majority of replicas (ADR-047 §3, Rev-2 F-1). The
   delta then becomes visible to readers. Between 6 and 7 the write is
   in the intent set (theorem D2b). Each acknowledged write enters the
   log exactly once; retries are recognised by their client idempotency
   key (I-L16, ADR-047 §5).

"Durable" admits page cache on replicated peers. Whole-cluster
correlated power loss inside the flush window is outside the failure
model (theorem Ax-F F4); `sync_per_write` closes it (I-L5).

---

## Read path

```
┌──────────┐                 ┌───────────────────┐
│  Client  │ ◄────────────── │ Gateway           │
│          │   plaintext     │                   │
└──────────┘   (over TLS)    └────────┬──────────┘
                                      ▲ 4. Derive DEK,
                                      │    decrypt
                             ┌────────┴──────────┐
                             │   View lookup     │
                             │ 1. Resolve path   │
                             │    or key to a    │
                             │    composition    │
                             │    and chunk refs │
                             └────────┬──────────┘
                                      │
                                      ▼
                             ┌──────────────────┐
                             │  Chunk Storage   │
                             │ 2. Read chunks   │
                             │ 3. EC decode if  │
                             │    degraded      │
                             └──────────────────┘
```

### Step by step

1. **View lookup.** The gateway resolves a path (POSIX) or key (S3) to
   a composition and its chunk references through a materialized view.
   The view is a projection of a prefix of the shard's truth (I-V2;
   theorem D9, clause R). The floor depends on the surface:
   - POSIX, NFS and FUSE readers see every write whose close or fsync
     completed before the read began (I-V3);
   - S3, object and native reads may be bounded-stale within
     `min(view preference, compliance floor)` (I-CS2, I-K9), and a read
     that presents a perspective sequence covers the client's own writes
     up to it (I-V5).

   A node that cannot serve a prefix at or above the floor answers
   unavailable, never "not found" (clause R).

2. **Chunk read.** Encrypted chunks are read from the devices. Inline
   content is read from the small-object store (ADR-030 §4).

3. **Reconstruction.** If a device is degraded, EC parity or a replica
   supplies the missing data.

4. **Decrypt.** The component acting for the tenant unwraps the chunk's
   object secret from the chunk reference under the tenant KEK, derives
   the DEK, and decrypts. ADR-042 §10 makes server-side decryption
   (`ServerOnly`) the default for native reads, served only over an
   encrypted binding (I-NG29). Its opt-in
   `TrustedCompute` mode answers a client that asks so with the sealed
   pieces and the DEK of each, and the client opens them; it requires the
   bucket's `crypto_shred_policy = best_effort` (ADR-042 §10.1).

5. **Return.** Plaintext goes to the authorized client. The client edge
   is exempt from I-K2 by design.

---

## Inline path (ADR-030)

Content below the shard's inline threshold rides in the delta instead
of chunk storage:

```
Client ──► Gateway ──► Composition
                         │
                         ▼
             Delta with inline payload
                         │
                         ▼
             Intent on min_acks replicas ──► ack
                         │
                         ▼
             Raft incorporates and replicates to voters
                         │
                         ▼
             State machine apply: offload payload
             to the per-node small-object store
```

Inline content is sealed exactly like a chunk and keyed by `chunk_id`
(ADR-003 Rev 2). For the small class, the data floor and the metadata
floor are the same intent (ADR-047 §7).

**Threshold.** The inline threshold is per shard: the minimum
affordable threshold across the nodes hosting the shard's voters
(I-SF1):

```
clamp(min(voter_budgets) / file_count_estimate, INLINE_FLOOR, INLINE_CEILING)
```

**Key invariants**:

- I-L9: inlined payloads are immutable; threshold changes apply
  prospectively only.
- I-SF5: inline content is offloaded to the small-object store on
  apply, and snapshots include it from there. The in-memory state
  machine holds no inline content after apply.
- I-SF6: delta GC deletes the matching small-object entries.
- I-SF7: per-shard Raft inline throughput is capped (default 10 MB/s);
  above the cap the effective threshold drops to `INLINE_FLOOR`.

---

## Cross-node data paths

### Raft replication

Each shard is an independent Raft group (ADR-026). The leader replicates
log entries (deltas, which are metadata) to the followers. Chunk
ciphertext never rides Raft. The Raft transport runs on the data fabric
over one TLS listener per node, multiplexed by shard (ADR-041, I-K2).

```
Leader ──► Follower 1 (AppendEntries)
       ──► Follower 2 (AppendEntries)
```

See [Raft Consensus](raft.md).

### Snapshot transfer

A follower that is too far behind, or a new voter, receives a snapshot.
The snapshot must let it rebuild the shard's truth: the shard base, the
retained deltas, and the inline content from the small-object store
(I-L4, I-SF5). The log may not be pruned past a base that a joining
replica cannot obtain (I-L4). ADR-040 §D6.2 names the base transfer.

### Chunk replication and EC

Chunks are placed across distinct physical devices within a pool by
deterministic hashing (CRUSH-like); no two EC fragments of one chunk
share a device (I-D4). Fragments travel over the chunk fabric, not over
Raft; the per-chunk refcount and placement record (cluster chunk state)
is Raft-replicated metadata (ADR-026).

A device failure triggers immediate repair from EC parity or replicas
(I-D1). A device is removed only after evacuation completes (I-D5,
ADR-050). Moving bytes between devices or tiers never changes the
folded state (theorem C9).

### Federation

Federated sites replicate asynchronously and converge eventually; there
is no cross-site Raft (I-CS3, theorem C8). Only ciphertext is
replicated, and the replication stream carries no key material. All
federated sites for a tenant use the same tenant KMS
([domain model](https://github.com/witlox/kiseki/blob/main/specs/domain-model.md)).
