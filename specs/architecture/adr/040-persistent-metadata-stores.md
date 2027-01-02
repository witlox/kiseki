# ADR-040: Persistent Metadata Stores (CompositionStore, ViewStore)

**Status**: Accepted (CompositionStore landed in commit 9e55e64; ViewStore landed in commit 2de72ff)
**Note (2026-12-15, ADR-003 Rev 2):** each chunk reference in a stored
`Composition` carries its chunk secret only as an opaque blob wrapped under
the tenant KEK. The hydrator copies the blob and never unwraps it, so the
composition store holds no unwrapped secret, whatever engine backs it. The
redb layout below is historical: ADR-022 rev-2 moved compositions to fjall,
and rev-7 moved views and removed redb.
**Date**: 2026-04-30 (proposed); 2026-05-03 (fully implemented)
**Deciders**: Architect role; implementer to execute after rev-2 adversary sign-off
**Context**: Phase 17 items 2 + 3 follow-ups from
`specs/implementation/phase-17-cross-node-followups.md`
**Related ADRs**: ADR-004 (schema versioning), ADR-011 (crypto-shred
TTL), ADR-016 (backup/DR), ADR-024 (device management + capacity),
ADR-026 (Raft topology), ADR-029 (raw block allocator),
ADR-030 (small-file placement), ADR-032 (async gateway ops),
ADR-036 (LogOps shard management)

## Revision history

- **rev 15** (2027-01-02, GH #716, architect defaults): §D11. An upload in
  parts stays in the memory of the node that began it, and every other node
  asks that one. Before, a part that came to another node was answered with
  "no such upload".
- **rev 14** (2026-12-30, I-C2, architect default): §D12. The row of an
  object that was replaced says by what, and leaves with its references. Record
  version 7 and store layout 8.
- **rev 13** (2026-12-25, I-L17, architect default): §D1.1 and §D6.2, for a
  shard that is split (ADR-033 §3a). A row says which shard counts its
  chunk references, a base says what its shard gave away, and installing
  one bars the shards it comes from from replaying their logs up to their
  cuts. Record version 5 and store layout 7; an older store is refused at
  open, as in rev 11.
- **rev 12** (2026-12-24, GH #540, owner decision): §D6.2. A member that
  was unreachable for `KISEKI_PRUNE_MEMBER_WAIT_S` is pruned past and needs
  a base when it returns. Architect defaults: the base also carries the
  namespaces the shard's log recorded, learners donate it as well as
  voters, and the member says which position it needs.
- **rev 11** (2026-12-24, I-V2, architect default): §D1.1. A row keeps the
  `hashed_key` of its object's Create, by which later deltas about the
  object are routed (ADR-033 §6). Record version 4 and store layout 6; an
  older store is refused at open, as in rev 8.
- **rev 10** (2026-12-24, I-V2, architect default): §D1.1, §D5.1 and the
  I-CP6 restatement. An object's Content-Type is part of its Create delta;
  before, it was set in the row of the node that took the write, after the
  answer, and no other node had it. A payload that does not authenticate
  under this node's keys stalls the hydrator like a missing key. Every
  delta must follow the one before it, not only the first of a poll.
- **rev 9** (2026-12-24, I-V2, architect default): §D1.1. A row says what
  it is, a file, a directory or a symlink, and can carry a verifier, mode,
  uid, gid and mtime. A sealed symlink target lies in it. Record version 3
  and store layout 4; an older store is refused at open, as in rev 8. The
  store also marks each namespace that ever had a directory.
- **rev 8** (2026-12-23, #340, owner decision D26e of 2026-12-18): §D1.1.
  No object name and no content type is stored in clear. Record version 2
  and store layout 3; an older store is refused at open. §D8's upgrade
  path does not apply to this step: it would need every tenant's key at
  boot.
- **rev 7** (2026-12-22, architect default): §D11. The hydration batch
  also records namespaces, and a boot without a control plane restores
  them. With a control plane nothing changes; #371 (D28b) stays open.
- **rev 6** (2026-12-18, GH #370, owner decisions D1 and D4 of
  2026-12-16): §D6.2 is built, and its install is amended. The base is
  installed **atomically with the hydrator's `last_applied_seq`**, not
  with the Raft snapshot commit. The reachable failure is a node that
  lost its composition store while its Raft state survived, and no
  snapshot install fires for it. `theorem.md` C5 requires recovery for any
  consumer behind the boundary, so the ADR's letter was narrower than the
  spec. The channel is a hydrator pull over the Raft aux transport. Stores
  of the old layout are refused at open (D4). §D6.3's
  `earliest_visible_seq` no longer answers 0 for a fully pruned log, and
  its "compaction is not enabled" premise is marked as superseded:
  watermark pruning has shipped since P3.
- **rev 5** (2026-12-16, GH #368): §D5.1 and the I-CP6 restatement
  follow I-CP6 as amended on 2026-12-15 (`theorem.md` §7 G35c). Past the
  transient-retry budget the hydrator alarms and keeps retrying; it no
  longer promotes the skip to permanent or advances past the delta. The
  earlier text accepted losing one acknowledged write to avoid a stall;
  the spec does not (`specs/escalations/2026-12-15-hydrator-exhausted-retries-advances-past-an-acked-write.md`).
  The code has stalled since 2026-12-16. **Not decided here:** the
  audited operator action that clears a dependency which can never
  arrive, and whether such a delta becomes D1's identity case (analyst).
  Until both exist, such a delta stalls its shard's hydrator.
- **rev 3** (Phase 23e): §D6.2 is decided, in engine-neutral terms. A
  shard snapshot carries the shard base and its boundary; the bundle's
  format and channel are implementation choices, not a sibling ADR
  (`theorem.md` G39e). §D6.1 is the regime before log compaction.
- **rev 1** (2026-04-30, commit `a08e479`): initial draft.
- **rev 2** (2026-04-30, this revision): incorporates adversary
  findings F-1..F-7 from
  `specs/findings/adr-040-adversary-review.md`.
  - F-1 → §D5 specifies the transient-vs-permanent skip algorithm,
    new invariant **I-CP6**.
  - F-2 → §D5 drops `last_applied_log_index`; only
    `meta.last_applied_seq: SequenceNumber` is stored.
  - F-3 → §D6.3 specifies the gap-detection mechanism (sequence-
    comparison; no new `LogOps` API needed).
  - F-4 → §D7 picks "configurable retry + observability" over
    write-through on the leader; adds two metrics.
  - F-5 → new §D8.1 places `PersistentStoreError` in the error
    taxonomy.
  - F-6 → new §D10 specifies the observability surface
    (9 metrics).
  - F-7 → new §D11 explicitly scopes persistence to
    `compositions` only; `namespaces` + `multiparts` stay
    in-memory.
  - F-8..F-17 acknowledged as Medium / Low — addressed inline
    during implementation review (auditor + post-impl adversary).
- **rev 3** (2026-05-05): write-behind queue amendment for the S3
  / FUSE hot path. The 2026-05-05 single-host profile run measured
  S3 mixed at 35–40 % of the May-3 baseline (3 370 op/s vs
  8 470 op/s) — flamegraph attributed the regression to the per-
  write redb write-transaction added by rev 1/2. See §"Write-
  behind amendment" below; pattern mirrors the chunk-store
  group-commit fix from `681de37` and the I-L5 amendment.
- **rev 4** (2026-05-06): rev-3's write-behind queue is **deleted**.
  The composition path moved off redb to fjall per ADR-022 rev-2;
  fjall's LSM memtable + WAL is what the rev-3 queue was emulating.
  A 2026-05-06 single-host profile measurement showed
  put-heavy lift from ~18 k op/s to 36 324 op/s and mixed lift from
  ~28 k op/s to 47 933 op/s. Throughout this ADR, read every
  occurrence of "redb" / "redb txn" / "redb commit" in the
  composition context as "the persistent composition backend"
  (currently fjall, ADR-022 §"Rev-2 amendment"). The trait, the
  encoding, the I-CP1 / I-CP6 invariants, the
  metric surface, and the namespace/multipart memory placement
  (§D11) are unchanged. The write-behind amendment below is
  retained for archaeology only — its overlay/drainer/fsync
  triple is replaced by fjall's native memtable + `PersistMode`
  knob.

## Write-behind amendment (rev 3, 2026-05-05)

**Problem.** rev 1/2 puts `CompositionStore::create` and
`bind_name` on the synchronous redb write-transaction path. Even
under `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS` (which only switches
durability from `Immediate` to `None`), redb's single-writer lock
serializes every PUT through one txn-commit per op, costing
~2-3 ms per op at c=16 — measured as a 60 % S3 throughput regression
vs. the in-memory baseline.

**Decision.** Composition writes adopt the same write-behind
pattern the chunk store uses (commit `681de37`):

1. **In-memory overlay first.** `PersistentRedbStorage` keeps a
   `parking_lot::RwLock<HashMap<CompositionId, CompositionRecord>>`
   overlay (and the analogous map for `name_index`). Every
   `put` / `bind_name` updates the overlay synchronously and
   enqueues the change on a bounded `tokio::sync::mpsc` channel.
   The op returns as soon as the overlay is updated — no redb
   write-transaction on the hot path.
2. **Reads check overlay → redb.** `get` / `lookup_name` do a
   read-lock on the overlay first; on miss, fall through to redb.
   This preserves read-after-write for any client that reads its
   own write through the same node, including the S3-PUT-then-GET
   case the smoke test exercises.
3. **Background drainer flushes batches.** A single async task
   drains the channel, batches up to `N` ops, and commits one
   redb write-transaction per batch. The batch boundary is the
   smaller of `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS` (default 100)
   and a max-batch size (default 1024). After commit, the drainer
   removes the just-flushed entries from the overlay.
4. **`fsync_pending` hook still works.** The existing
   `register_fsync_hook` path now drains the queue *and* fsyncs
   redb, so POSIX `fsync(2)` from FUSE / NFS clients gets
   correct durability semantics without waiting for the periodic
   tick. (Same hook contract as today; the implementation just
   has more to flush.)

**Source-of-truth model unchanged.** Composition state is
authoritatively held in the raft log; redb is a cache for fast
restart hydration. A single-node hard crash that loses queued-but-
not-flushed entries is recovered by raft-log replay on rejoin
(same recovery path as a corrupt or missing
`compositions.redb` — already specified in §D5/D6).

**Read-path consistency.** The overlay is the *primary* state
during the in-flight window. Reads MUST consult the overlay
before redb; the `RwLock` read path is uncontended for the common
case. New invariant **I-CP9**: every `get` and `lookup_name` reads
overlay-then-redb in that order, and every `put` / `bind_name`
inserts into the overlay *before* enqueuing for the drainer.
Violating this ordering re-introduces the read-after-write race.

**Loss windows.** Same as chunk-store group commit (I-L5): a
single-node hard reset within `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS`
of an unflushed write loses the local copy on that node only.
Multi-node R-3 / EC-4+2 + scrub recover via raft-log replay on
rejoin. Operators with stricter requirements set the interval to
0 to fall back to the rev-1/2 synchronous path.

**Knobs (env vars unchanged).**

- `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS` (default `100`): batch
  flush cadence. `0` disables the queue and uses
  `Durability::Immediate` per write (rev-1/2 behavior).
- New: `KISEKI_COMPOSITION_QUEUE_MAX` (default `4096`): bounded
  queue capacity. Backpressure once full — writers block until
  the drainer commits a batch.

**Out of scope for this amendment.** Multi-tenant queue
isolation. The drainer is global per node; a noisy tenant can
delay another tenant's flush. Re-evaluate if telemetry shows
queue saturation in practice. Raft-side composition replication
is also unaffected — this amendment only changes the redb-cache
write path on the leader.

## Problem

Phase 16f closed cross-node correctness for the gateway path: chunks
fan out via fabric, and the composition hydrator (Phase 17 item 1
extension) keeps each follower's `CompositionStore` in sync with the
Raft-replicated delta log. But both `CompositionStore` and `ViewStore`
are still in-memory `HashMap<Id, T>` structures populated entirely by
hydration:

- **Composition record**: ~280 B per object (per ADR-030 §1's metadata
  table). 1M compositions/node ≈ 280 MB; 10M ≈ 2.8 GB; 1B is a
  non-starter on any reasonable host.
- **View record**: similar shape, similar wall.
- **Hydration cost on restart**: a node that restarts replays every
  delta in its log, calling `create_at` per record. With 10M
  compositions this is many seconds of cold-start hydration during
  which the gateway returns 404 for everything (the read-path retry
  budget is 1 s; longer hydration → spurious failures).
- **Late-joining nodes**: a node that joins after openraft compacts
  its log (future, not yet enabled in the codebase) will receive a
  Raft snapshot rather than the full delta history. The current
  hydrator has no way to seed compositions/views from a snapshot — it
  only knows how to fold Create/Update/Delete deltas. So a node that
  joins post-compaction misses every composition that existed before
  the snapshot.

ADR-040 makes both stores persistent (redb-backed), sequence-tracked,
crash-safe, and snapshot-aware so all three problems get handled by
the same change.

## Scope

- `CompositionStore` and `ViewStore` get redb-backed siblings:
  `PersistentCompositionStore` and `PersistentViewStore`. The
  in-memory implementations stay (test fixtures use them; single-node
  deployments without `KISEKI_DATA_DIR` use them too).
- Hydrator gains durable `last_applied_seq` + a snapshot-reseed entry
  point so a Raft `install_snapshot` event resets the persistent
  state correctly.
- Out of scope: the existing `cluster_chunk_state` redb owned by the
  per-shard Raft state machine (already persistent, already
  snapshot-aware, already correct for its layer). Compositions and
  views are siblings, not children, of that store.

## Decision

### D1. Storage layout

> **Engine note (historical).** This section was written for redb (ADR-022 rev-1). Since ADR-022 rev-2 the composition store is fjall, and rev-7 removed redb. The decision is the contract stated here (what is atomic, what survives a crash, what is transferred), not the engine. File names and APIs below are the rev-1 sketch.

One redb file per logical store, sibling to existing per-node redbs:

```
KISEKI_DATA_DIR/
├── chunks/                            existing — block-device + manifest
│   ├── data.dev
│   └── meta.json
├── small/                             existing — ADR-030 inline content
│   └── objects.redb
├── raft/                              existing — openraft log + state
│   └── log.redb
└── metadata/                          NEW (ADR-040)
    ├── compositions.redb
    └── views.redb
```

Each redb has two tables:

```rust
// compositions.redb
const COMPOSITIONS: TableDefinition<'_, &[u8;16], &[u8]>
    = TableDefinition::new("compositions");      // value = postcard(Composition)
const META: TableDefinition<'_, &str, &[u8]>
    = TableDefinition::new("meta");              // see D4

// views.redb
const VIEWS: TableDefinition<'_, &[u8;16], &[u8]>
    = TableDefinition::new("views");             // value = postcard(ViewDescriptor + ViewState)
const META: TableDefinition<'_, &str, &[u8]>
    = TableDefinition::new("meta");
```

**Why redb (not sled, not lmdb-rs):**
- Workspace already uses redb in `kiseki-chunk::SmallObjectStore` and
  in the openraft state-machine log store. Adding redb is zero
  dependency growth.
- Single-writer / multi-reader transactional model matches the
  hydrator-only-writes shape (only one hydrator per node; gateway
  reads come from the LRU cache layer below).
- Crash-consistent on commit (fsync on `WriteTransaction::commit`).

**Why postcard (not bincode, not JSON):**
- `postcard` is in the workspace already; bincode is not.
- Compact, deterministic, no schema drift via field reordering when
  derived `serde::Serialize`.
- Schema versioning via a leading `u8` discriminator on each record.
  See D8.

### D1.1. Object names are sealed (rev 8, I-L7)

A composition's name and content type belong to the tenant-encrypted part
of a delta (I-L7), so the store that a delta is applied to does not hold
them in clear either.

- **Lookup.** The name index is keyed by `namespace id || token`, where
  the token is a MAC over the namespace id and the name. The row's value is
  `composition id || sealed name`.
- **Keys.** One set per tenant, derived from the tenant root, not from a
  KEK epoch: a rotation leaves stored names readable and a crypto-shred
  ends them. The store never holds a key; each operation brings one. A
  check value per namespace, stored with its first name, tells a wrong key
  from an unknown name.
- **Content type.** It travels in the Create delta (rev 10). In the row it is
  sealed under a key of its composition.
- **Routing.** The token is also the `hashed_key` of every delta about the
  name, so it is in the header, in clear, and says there what the index
  says here: that a name is used again, never which one (ADR-033 §6).
- **Listing.** Tokens have no useful order, so a listing opens every name
  of the namespace and filters by prefix after that.
- **Hydration.** A delta that carries a name or needs one is applied only
  with the owner's key. Without it the hydrator waits; for a crypto-shredded
  tenant it moves on.
- **Base transfer (§D6.2).** Pages carry tokens, sealed names and the check
  values. The message format is versioned; another version is refused.
- **What a reader of the disk still learns.** How many names a namespace
  has, their lengths, and whether two rows name the same object
  (`theorem.md` D12 (d)).

### D2. Encoding

> **Engine note (historical).** This section was written for redb (ADR-022 rev-1). Since ADR-022 rev-2 the composition store is fjall, and rev-7 removed redb. The decision is the contract stated here (what is atomic, what survives a crash, what is transferred), not the engine. File names and APIs below are the rev-1 sketch.

Each `Composition` and `ViewState` record is encoded as:

```
[1 byte: schema version, currently 1]
[postcard-serialized struct]
```

Decoders match on the leading byte; an unknown version returns a
typed `SchemaTooNew` error so a node running an older binary against
a newer redb refuses to corrupt state silently. See D8 for the
upgrade path.

### D3. Hot-tail caching

> **Engine note (historical).** This section was written for redb (ADR-022 rev-1). Since ADR-022 rev-2 the composition store is fjall, and rev-7 removed redb. The decision is the contract stated here (what is atomic, what survives a crash, what is transferred), not the engine. File names and APIs below are the rev-1 sketch.

A bounded LRU sits in front of each redb reader. Hits skip the redb
transaction; misses fall through and populate the cache:

```rust
pub struct PersistentCompositionStore {
    db: Arc<Mutex<redb::Database>>,    // sync; redb txns are sync
    cache: Arc<Mutex<LruCache<CompositionId, Composition>>>,
    last_applied: Arc<Mutex<SequenceNumber>>,
}
```

**Cache size**: `KISEKI_COMPOSITION_CACHE_ENTRIES` env, default
100 000. At ~280 B/record that's ~28 MB max — cheap. Operators
sizing for billions of total objects don't cache them all; the
working-set assumption is that recently-written compositions are the
read-hot ones.

**Eviction**: classic LRU. The `lru` crate is in the workspace dev
chain via `kiseki-client::cache`; promote to a regular dep.

**Cache-vs-redb consistency**: the hydrator holds the redb write
transaction and updates the cache *after* the txn commits, in the
same critical section. A reader that races the writer either sees
the pre-commit cache value (stale, but bounded by the next
hydrator poll interval) or the post-commit value (current). Never
torn.

### D4. Lock semantics

> **Engine note (historical).** This section was written for redb (ADR-022 rev-1). Since ADR-022 rev-2 the composition store is fjall, and rev-7 removed redb. The decision is the contract stated here (what is atomic, what survives a crash, what is transferred), not the engine. File names and APIs below are the rev-1 sketch.

Three locks, three responsibilities:

| Lock | Type | Held for | Held across `.await`? |
|---|---|---|---|
| Outer `tokio::sync::Mutex<dyn CompositionStore>` (gateway-side) | tokio | full read path including chunk fetch | yes — pre-existing |
| Inner `std::sync::Mutex<redb::Database>` | std | one redb transaction | no |
| Inner `std::sync::Mutex<LruCache>` | std | cache lookup or insert | no |

**Critical rule**: the outer tokio Mutex is held across awaits (the
gateway reads chunks while holding it, pre-existing pattern from
ADR-032). The inner redb + cache locks must NEVER be held across an
await: redb txns are sync and short, the LRU update is sync and
short. The persistent store implements its trait methods as `async
fn` for API symmetry with the in-memory store, but each method's
body is non-async — it acquires the std::sync::Mutex, does its
work, releases, returns.

This avoids the documented `tokio::sync::Mutex::blocking_lock` panic
risk and is the pattern `kiseki-chunk::SmallObjectStore` already
uses.

### D5. Crash semantics — atomic `last_applied + state`

> **Engine note (historical).** This section was written for redb (ADR-022 rev-1). Since ADR-022 rev-2 the composition store is fjall, and rev-7 removed redb. The decision is the contract stated here (what is atomic, what survives a crash, what is transferred), not the engine. File names and APIs below are the rev-1 sketch.

The hydrator's invariant (Phase 16f, Phase 17 item 1):
**`last_applied_seq` advances only when the corresponding state
change has been durably committed AND the state change either
applied successfully or is intentionally a no-op for this
operation type.**

The "intentionally a no-op" qualifier closes adversary finding
F-1 (Phase 17 item 1's hydrator advanced `last_applied` past
failed `update_at` calls, losing the Update permanently with
persistence). The transient-vs-permanent skip algorithm in §D5.1
implements the qualifier.

Per hydrator poll, the durable persistence point:

```
begin_write()
  for each delta in this poll's batch (advance scope, see D5.1):
    apply (insert / update / delete in COMPOSITIONS table)
  meta.put("last_applied_seq", advanced_to_seq)   # SequenceNumber, see F-2
commit()       <-- single fsync
update LRU cache atomically with the lock window (D3)
```

Note: only `last_applied_seq` (the per-shard delta sequence) is
persisted. The openraft `log_index` is **not** stored — the
hydrator reads via `LogOps::read_deltas(SequenceNumber)` and has
no occasion to convert. Any future ADR that needs log-index
alignment (e.g. snapshot coordination — D6.2) introduces the
mapping there, not here.

If the process crashes between `apply` and `commit`, redb's
journaling rolls everything back; on restart, `last_applied_seq`
reads the value from before the failed batch. If the process
crashes between `commit` and the LRU update, the next read pays a
redb miss and re-hydrates the cache — correct, just slightly slow.

Bound on lost work: at most one batch (default 4000 deltas,
`KISEKI_HYDRATOR_BATCH`, #231) per crash. The hydrator picks up
where it left off on restart.

#### D5.1. Transient skip vs permanent skip

A delta in the poll batch falls into one of three buckets when
the hydrator tries to apply it:

| Outcome | What happened | Action |
|---|---|---|
| **Applied** | apply method returned Ok | advance `last_applied_seq` past this delta |
| **Permanent skip** | the delta is structurally un-applyable: bad payload length, unknown OperationType, decode error, etc. | advance `last_applied_seq` past it; increment `kiseki_composition_hydrator_skip_total{reason=...}` at warn level |
| **Transient skip** | apply returned a `MaybeRecoverable` error (e.g. `update_at` got `CompositionNotFound`, `create_at` got `NamespaceNotFound`) | DO NOT advance past this delta on this poll; bump the per-delta retry counter; return early from this poll |

A transient skip blocks all later deltas in the same poll
batch. The next poll re-reads from this delta's sequence and
retries. The retry counter is in-memory (it doesn't have to
survive a crash — on restart, the loop just retries from
durable `last_applied_seq + 1` and the counter resets). When the
counter exceeds `KISEKI_HYDRATOR_TRANSIENT_RETRIES` (default
**100**, ≈ 10 s at 100 ms poll cadence), the hydrator escalates:

- log at error with the delta's seq + tenant + comp_id;
- emit `kiseki_composition_hydrator_stalled = 1`;
- keep retrying, and do **not** advance past the delta (rev 5,
  I-CP6 as amended). Advancing would leave the store differing from
  the log once the dependency arrives, and lose the acknowledged write
  once the log is pruned past it.

Operators alarming on the stalled gauge can investigate. Common
cause: namespace not yet replicated to this node (Phase 18
territory); the stall clears when it arrives. A dependency that can
never arrive (a namespace that was never created) stalls the shard's
hydrator until an operator acts. That action must be explicit and
audited, never a timeout; it is not yet designed (rev 5).

Rev 2 to rev 4 said: past the budget, advance past the delta
("refusing forever blocks worse failure modes than losing one
record") and count `reason="exhausted_retries"`. That label is no
longer emitted.

This is the algorithmic shape; the implementer picks the exact
typed-error mapping. The minimum surface:

```rust
pub enum HydratorOutcome {
    Applied,
    PermanentSkip { reason: &'static str },
    TransientSkip { reason: &'static str },
}
```

`update_at` and `create_at` return enough information for the
hydrator to map to the right variant. See I-CP6.

### D6. Snapshot integration

> **Engine note (historical).** This section was written for redb (ADR-022 rev-1). Since ADR-022 rev-2 the composition store is fjall, and rev-7 removed redb. The decision is the contract stated here (what is atomic, what survives a crash, what is transferred), not the engine. File names and APIs below are the rev-1 sketch. §D6.2 is the exception: rev 3 states it engine-neutrally.

Two regimes — current and future:

**D6.1 Current (no openraft log compaction).** The state machine's
`install_snapshot` populates `inner.deltas` with every delta in the
snapshot. The hydrator on the receiving node, even with
`last_applied_seq = 0` (fresh node), polls `read_deltas` and gets
the deltas back. No new mechanism needed — the persistent store
gets populated organically as the hydrator processes deltas.

**The receiver's `last_applied_seq` is not pre-seeded by the
snapshot install.** It still starts at 0 (or whatever was in the
node's previous redb). The hydrator iterates the deltas the
snapshot exposed and converges. **This is the only behavior that
works without a coordinated bundle transfer**, and it's correct
*as long as* the snapshot exposes the full delta history (which it
does today).

**D6.2 Base transfer (decided, rev 3).** Once log compaction prunes
deltas below the boundary `b`, a replica that joins or falls behind
cannot rebuild the shard from deltas alone: everything below `b` exists
only as the shard base `κ_s,b` (`theorem.md` D4). The shard snapshot at
boundary `b` therefore carries:

1. the composition store's state as of `b` — the base itself, the store
   whose abstraction is `κ_s,b` (`I-X3`); and
2. `b`, recorded as the store's `last_applied_seq`.

On install, the receiver makes the base current **atomically with its
hydrator's `last_applied_seq`** (rev 6; rev 3 said "with the Raft state
machine's snapshot commit"): one batch replaces the shard's rows, sets
`last_applied_seq = p` and clears the shard's halt, or none of it happens.
The hydrator then resumes from `p + 1`, so the receiver's truth is
`(κ_s,p, L_s[p..], I_s)` with nothing missing. A base `(κ_p, p)` with
`p ≥ b` serves, since under (T)'s compaction line it equals `κ_b` advanced
by the retained deltas up to `p`.

Rev 6 records the construction:

- **Trigger and channel (D1).** A hydrator halted on positive gap
  evidence pulls the base from one of the shard's other members over the
  Raft aux transport, paged; a learner donates too (rev 12). It names the
  position it needs, and a donor whose base ends before it is passed over. A donor whose own hydrator for the shard is
  halted refuses. The donor serves every page from one consistent read.
- **Acceptance.** The receiver installs only a base that is ahead of its
  own position (never regress) and whose `p + 1` reaches the log's
  `earliest_visible_seq` (the retained log continues where the base
  ends). Otherwise it stays halted and retries.
- **Attribution.** The store records which log shard's hydrator last
  wrote each row, because `Composition.shard_id` is the namespace's shard,
  not the log's. Name bindings travel with their composition. A row the
  node wrote itself before its Create delta was hydrated (an NFS create, a
  multipart complete) is attributed when that delta is applied (amended
  2026-12-23: it was left without an owner, and so out of every base the
  node donated).
- **Namespaces (rev 12).** The base carries the namespaces the shard's log
  recorded (§D11), whose deltas are pruned like any other.
- **Splits (rev 13).** The base carries the parts its shard gave to other
  shards. Its rows are newer than what the logs of the shards it comes
  from say up to their cuts, so the same batch notes for each of those that
  only a base may bring it that far.
- **Layout (D4).** A store written before attribution is refused at
  open; the operator wipes it and the node pulls its bases.
- **Limits.** Donor and receiver each hold one base in memory during a
  pull. The pull uses the same transport security as the watermark
  gather.

- **When a member needs it (amended 2026-12-24, GH #540).** A member that
  lost its store, and one that was unreachable for
  `KISEKI_PRUNE_MEMBER_WAIT_S` (default 24 h): after that the leader's
  watermark round prunes without it (I-L4). It is left out only if it
  neither answered the round nor acknowledged Raft traffic for that long,
  counted by the current leader, and only while a majority of the voters
  have reported a position and no change of voters is under way. The
  leader may be unable to reach a member that still reaches the leader, so
  the boundary then also stays at or below the log's tip of 20 s ago: a
  node answers object reads on one confirmation for at most 10 s, whatever
  staleness a namespace prefers, so what such a member still answers from
  is not behind the boundary.

Views are not part of the truth. They are rebuilt from the base and the
retained suffix (`I-V1`); a bundle may carry them only as an
optimisation. Wrapped object secrets travel inside the composition
records as opaque blobs, never unwrapped (ADR-003 Rev 2).

This is the construction of the transferable base that `I-L4` and
`theorem.md` `D_truth` require. The bundle's wire format, and whether it
travels inside the Raft snapshot or over a side channel, are
implementation choices recorded with the implementation.

**D6.3 Self-defense — gap detection via `earliest_visible_seq`.**

> Amended 2026-05-19 (issue #87). The original §D6.3 used
> `shard_health.tip > last_applied` as the empty-deltas gap
> proxy and explicitly rejected adding an
> `earliest_visible_seq` API as "more surface than this case
> justifies" (adversary finding F-3). Production incident
> 2026-05-19 (default-profile GCP cluster, 6 storage nodes)
> proved that proxy is unsound: `tip` advances on every
> `append_delta` AND on `install_snapshot` (state_machine.rs:589
> sets `inner.tip = snap.tip` then replaces `inner.deltas`).
> A follower receiving a compacted snapshot, OR any node where
> a freshly-provisioned shard sits idle while sibling shards
> emit deltas, can observe `tip > 0 && deltas.is_empty()`
> from a benign state. The proxy fired on those benign states,
> the halt persisted, and the node-global halt flag (storage.rs:
> 291–293, see I-CP5b) propagated to every reader → cluster-wide
> read outage. The corrected rule positively distinguishes
> "compaction GC'd entries we hadn't read" from every other
> source of `tip` advance.

The hydrator detects compaction by reading the **earliest
sequence still visible to the log**, not by inferring it from
`tip`. The trait `LogOps` gains:

```rust
async fn earliest_visible_seq(
    &self,
    shard_id: ShardId,
) -> Result<SequenceNumber, LogError>;
```

For an `OpenRaftLogStore`-backed shard this is
`inner.deltas.first().map(|d| d.header.sequence).unwrap_or(SequenceNumber(0))`
— i.e., the actual lowest sequence still in the state-machine
view, after any truncate/compact. `SequenceNumber(0)` means
"no deltas have been seen" and is treated as "no compaction yet."

> **Amended rev 6 (#370).** When every delta has been pruned, the answer
> is `min(B, tip + 1)` for the GC boundary `B`, not 0. A reader below
> that wants a delta that existed (at most the tip) and was pruned (below
> `B`), which is positive evidence. Answering 0 hid a fully pruned log
> from a replica that lost its composition store.

After `read_deltas(from = last_applied + 1, to = last_applied + 1000)`:

| Response | Meaning | Action |
|---|---|---|
| Non-empty, first delta's `sequence == last_applied + 1` | Normal advance — no gap. | Apply per §D5.1. |
| Non-empty, first delta's `sequence > last_applied + 1` | **Gap** — positive evidence: a delta exists at `sequence = S` but `S > last_applied + 1`, so the entries in `(last_applied, S)` are not in the visible window. | **Halt mode** (see below). |
| Empty AND `earliest_visible_seq > last_applied + 1` | **Gap** — positive evidence: the log's lowest visible sequence is past our expected next, so the entries we wanted have been GC'd. | **Halt mode**. |
| Empty AND `earliest_visible_seq <= last_applied + 1` | Steady state. `tip` may be `> last_applied` (snapshot install in flight; fresh shard; transient race between `append_delta_inner`'s `tip++` and `deltas.push`); the hydrator's view will converge on the next poll. **Not a halt condition.** | Sleep until next poll. |
| Empty AND `earliest_visible_seq` query failed | Transient log error. | Sleep until next poll. |

The asymmetry between the second and third rows is the load-
bearing claim: a non-empty response with a skipped sequence is
positive evidence of compaction (we *see* sequence S without
seeing S-1). An empty response with `earliest_visible_seq` past
us is also positive evidence (the log itself says S-1 is gone).
An empty response with `earliest_visible_seq <= last_applied+1`
is *not* positive evidence — it's consistent with any number of
benign states, so the hydrator just waits.

**Halt mode**: the hydrator emits one `tracing::error!` per minute
(throttled — don't spam the log), sets the
`kiseki_composition_hydrator_stalled` gauge to 1, and stops
polling for new deltas. It still serves reads from the existing
persistent store; reads of compositions created before the
compaction continue to work, reads of compositions created after
the compaction return 404 (the hydrator can't catch up without
operator intervention).

> **Superseded by rev 6.** §D6.2 is built: a halted hydrator pulls the
> shard base from a peer voter and resumes without an operator. The
> procedure below still works, since a wiped store pulls its bases, but
> it is no longer the only recovery. The premise "log compaction is not
> enabled" below has been false since P3's watermark pruning shipped.

**Operator recovery procedure** (historical, before D6.2):

1. Stop the kiseki-server process on this node.
2. Delete `KISEKI_DATA_DIR/metadata/compositions.redb` and
   `views.redb`.
3. Start kiseki-server. The hydrator initializes empty stores
   (D9 first-boot path), receives the next openraft snapshot
   (which includes all visible deltas), and re-hydrates from
   scratch.

This procedure has cluster-side impact (the recovering node
returns 404 for cross-node reads during re-hydration) but is
correct. Document as the operational SOP for "a node was offline
long enough for log compaction to outrun it" until the compaction-
aware ADR ships.

**Why this is OK as a precondition for ADR-040 and not a blocker
for the ADR sibling that turns on log compaction:**

- Log compaction is **not** enabled in the codebase today (the
  Raft state machine's snapshot includes all deltas, see
  §D6.1). So halt-mode never fires in steady state.
- When compaction is enabled by a sibling ADR, that ADR's design
  must address the bundle-transfer protocol; halt-mode is the
  conservative "fail loud" stance that lets us turn compaction
  on without first solving D6.2 perfectly.

### D7. Concurrency

> **Engine note (historical).** This section was written for redb (ADR-022 rev-1). Since ADR-022 rev-2 the composition store is fjall, and rev-7 removed redb. The decision is the contract stated here (what is atomic, what survives a crash, what is transferred), not the engine. File names and APIs below are the rev-1 sketch.

- **One hydrator per node.** Enforced by the runtime (single spawn
  in `runtime.rs`). redb's single-writer transaction model would
  serialize concurrent writers anyway, but we don't rely on that —
  the runtime is the gate.
- **Gateway reads** acquire the outer tokio Mutex (existing
  pattern), then call `PersistentCompositionStore::get(comp_id)`
  which acquires the LRU mutex. Multiple concurrent reads serialize
  on the LRU mutex *only* during the brief lookup; cache hits don't
  touch redb.
- **Gateway writes (Create/Update/Delete via emit-delta path)** do
  *not* touch the persistent store directly. The leader's local
  state converges via its own hydrator, which sees the deltas the
  gateway just appended to the Raft log. This means a write-then-
  read on the leader pays the hydrator's poll latency
  (≤ 100 ms baseline) plus apply time (depends on batch size and
  redb commit latency). Phase 16f's gateway-side retry budget
  absorbs this; rev 2 makes the budget configurable and observable
  to address adversary finding F-4.

  - **`KISEKI_GATEWAY_READ_RETRY_BUDGET_MS`** (env, default 1000):
    bounds the read-path retry on `CompositionNotFound`. It can be
    lowered. *(Amended 2026-12-24, I-K9: 1000 is also the most it can
    be. A read may spend it twice, and HIPAA allows reads 2 s old.)*
  - **`kiseki_gateway_read_retry_total`** (counter, label `node_id`):
    every read that exited the retry loop with a hit. Steady-state
    rate is ~1× the cross-gateway read rate.
  - **`kiseki_gateway_read_retry_exhausted_total`** (counter, label
    `node_id`): every read that hit the budget without resolving.
    A non-zero rate means the budget is too tight for the current
    hydrator latency. Operators alarm on this and either bump the
    budget or investigate hydrator stall (which has its own
    metrics — see §D10).

  Alternative considered: write-through on the leader (gateway
  also writes to local persistent store on emit-success).
  **Rejected** because (a) it's redundant — the hydrator does it
  ~100 ms later anyway, (b) it introduces a partial-success
  failure mode (emit succeeds, local write fails — which does the
  client see? the cluster says "yes" but the leader's local state
  says "no"), (c) it needs rollback on emit failure (mirroring
  ADR-032's rollback for in-memory state), adding complexity.
  Sticking with eventual-consistency-plus-bounded-retry preserves
  the single-consistency-model property: every node sees the
  composition once the hydrator has applied the delta.

### D8. Schema versioning

> **Engine note (historical).** This section was written for redb (ADR-022 rev-1). Since ADR-022 rev-2 the composition store is fjall, and rev-7 removed redb. The decision is the contract stated here (what is atomic, what survives a crash, what is transferred), not the engine. File names and APIs below are the rev-1 sketch.

Each persisted record is `[1 byte version][postcard payload]`. The
current version is `2` for compositions (rev 8, which replaced version 1
without an upgrade path) and `1` for views. When a future schema change happens:

- Backwards-compatible additions (new optional fields): bump payload
  format inside version 1; old code reads optional fields as
  `None` and forward-compatible.
- Breaking changes: version 2. Decoder for version 1 stays,
  decoder for version 2 is added. A meta-key
  `meta.put("schema_version", &[2])` records the on-disk version.
  On open: if `schema_version > binary_version`, refuse to start
  with a clear "binary too old, downgrade not supported" error. If
  `schema_version < binary_version`, run the upgrade path (read v1
  records, write v2 records, bump `schema_version`). One-shot, no
  rollback.

ADR-004 (schema versioning) covers the broader pattern; this
section says the redb stores opt into it.

### D8.1. Typed errors (`PersistentStoreError`)

> **Engine note (historical).** This section was written for redb (ADR-022 rev-1). Since ADR-022 rev-2 the composition store is fjall, and rev-7 removed redb. The decision is the contract stated here (what is atomic, what survives a crash, what is transferred), not the engine. File names and APIs below are the rev-1 sketch.

Closes adversary finding F-5: the rev 1 ADR named `SchemaTooNew`
without placing it in the error taxonomy.

A new module `kiseki_composition::persistent::error` introduces:

```rust
pub enum PersistentStoreError {
    /// I/O against the underlying redb (open, read, write, fsync).
    Io(io::Error),
    /// The on-disk record carries a schema_version this binary
    /// doesn't know how to decode. Surfaced as "binary too old".
    SchemaTooNew { found: u8, supported: u8 },
    /// Postcard decode failure — payload bytes don't match the
    /// declared schema_version's struct shape.
    Decode(String),
    /// A persistent-store call delegated to an in-memory
    /// `CompositionStore` operation (e.g. `create_at` rule
    /// validation) and that returned a domain error.
    Composition(#[from] CompositionError),
    /// redb commit failed — surfaced separately so operators can
    /// distinguish from raw I/O.
    Commit(String),
}
```

**Gateway boundary.** `GatewayError` does NOT gain a new variant.
The persistent-store layer maps every variant to
`GatewayError::Upstream(format!("..."))` and increments
`kiseki_composition_decode_errors_total{kind=...}` (see §D10).
Operators get the metric label for alarm routing; the error
string carries the human-readable detail. This keeps
`GatewayError` stable; the type-discriminator lives in metrics.

`error-taxonomy.md` is updated to list `PersistentStoreError` in
the persistent-store row, mapped to `GatewayError::Upstream`.

### D9. Migration from in-memory

> **Engine note (historical).** This section was written for redb (ADR-022 rev-1). Since ADR-022 rev-2 the composition store is fjall, and rev-7 removed redb. The decision is the contract stated here (what is atomic, what survives a crash, what is transferred), not the engine. File names and APIs below are the rev-1 sketch.

First-boot detection: opening a path that doesn't exist creates an
empty redb with `meta.schema_version = 1` and `meta.last_applied_seq
= 0`. The hydrator runs from delta sequence 1 and rebuilds the store.

For an existing cluster upgrading from Phase 16f to Phase 17 item 2:
the in-memory store is replaced by the persistent one; on first
boot, the persistent redb is empty; the hydrator processes the full
delta history. For a 10 M-composition cluster this could take tens
of seconds — acceptable as a one-time per-node cost. The gateway
read path's 1-second retry will surface as 404s during this window;
operators should drain reads from a node before upgrading it. This
is acceptable because the upgrade is a planned operation, not a
crash recovery.

### D10. Observability surface

> **Engine note (historical).** This section was written for redb (ADR-022 rev-1). Since ADR-022 rev-2 the composition store is fjall, and rev-7 removed redb. The decision is the contract stated here (what is atomic, what survives a crash, what is transferred), not the engine. File names and APIs below are the rev-1 sketch.

Closes adversary finding F-6: rev 1 was silent on metrics, leaving
operators no way to diagnose F-1 (silent skip), F-4 (RYW retry
budget exhaustion), or F-8 (commit failure stalls). The
implementer adds these counters / gauges / histograms to
`crates/kiseki-server/src/metrics.rs` alongside the existing
`KisekiMetrics::fabric` block (Phase 16 pattern):

| Metric | Type | Labels | Purpose |
|---|---|---|---|
| `kiseki_composition_redb_size_bytes` | gauge | — | disk-fill alarm; ties to ADR-024 budget |
| `kiseki_composition_count` | gauge | — | growth tracking |
| `kiseki_composition_lru_capacity` | gauge | — | sizing context |
| `kiseki_composition_lru_hit_total` | counter | — | tune cache size |
| `kiseki_composition_lru_miss_total` | counter | — | tune cache size |
| `kiseki_composition_lru_evicted_total` | counter | — | thrashing detection |
| `kiseki_composition_hydrator_apply_duration_seconds` | histogram | — | RYW retry budget rationale (F-4) |
| `kiseki_composition_hydrator_last_applied_seq` | gauge | `shard_id` | replication lag |
| `kiseki_composition_hydrator_skip_total` | counter | `reason` (∈{`bad_payload`,`unknown_op`,`schema_too_new`,`decode`}; `exhausted_retries` was removed in rev 5) | catches F-1 |
| `kiseki_composition_hydrator_stalled` | gauge | — | halt-mode signal (D5.1, D6.3) |
| `kiseki_composition_redb_commit_errors_total` | counter | — | catches F-8 (disk full, I/O) |
| `kiseki_composition_redb_read_txn_active` | gauge | — | reader contention (F-11) |
| `kiseki_composition_decode_errors_total` | counter | `kind` (∈{`schema_too_new`,`postcard`,`length`}) | F-5 typed-error visibility |

Plus the gateway-side retry metrics from §D7:

| Metric | Type | Labels | Purpose |
|---|---|---|---|
| `kiseki_gateway_read_retry_total` | counter | — | retry rate baseline |
| `kiseki_gateway_read_retry_exhausted_total` | counter | — | F-4 alarm |

The same shape applies to the persistent ViewStore (replace
`composition` with `view` in the metric names). The implementer
factors a small helper to avoid duplication.

### D11. Persistence scope — only `compositions`

> **Engine note (historical).** This section was written for redb (ADR-022 rev-1). Since ADR-022 rev-2 the composition store is fjall, and rev-7 removed redb. The decision is the contract stated here (what is atomic, what survives a crash, what is transferred), not the engine. File names and APIs below are the rev-1 sketch.

Closes adversary finding F-7: rev 1 said "make CompositionStore
persistent" without distinguishing the three independent maps
the struct holds.

Only the **`compositions: HashMap<CompositionId, Composition>`**
map is moved to redb. The other two stay in-memory:

- **`namespaces: HashMap<NamespaceId, Namespace>`** stays
  in-memory, recreated on every boot. The bootstrap "default"
  namespace is installed by `runtime.rs` (Phase 16f §D6.3
  fix — installed on every node, not gated on
  `cfg.bootstrap`). Tenant-created namespaces aren't replicated
  yet; that's Phase 18 territory and gets its own ADR with its
  own replicate-and-persist path.
  **Amended by rev 7.** Where there is a control plane, it is the truth
  and re-registers at boot the namespaces it created, with their
  creation-time settings (GH #192); a namespace whose provisioning failed
  is not among them (#371). Where there is none, a
  namespace exists only as a `NamespaceCreate` delta, which a restart
  does not replay, so every created bucket was lost. The hydrator now
  records the namespace in the batch that moves `last_applied_seq` past
  the delta (I-CP1), and such a boot restores it. The record is not a
  second truth: it is what the log says up to that position, and a node
  with a control plane does not read it.
- **`multiparts: HashMap<String, (MultipartUpload, NamespaceId)>`**
  stays in-memory. In-flight multipart uploads are dropped on
  restart, consistent with current S3 semantics: an S3 client
  treats a server-side state loss as an aborted upload and
  retries (the `Initiate Multipart Upload` returns a fresh
  `upload_id` on retry). Persisting them across restart
  resurrects state from a different client session — the wrong
  semantics.
  **Amended by rev 15.** The upload stays where it is, and a client may go
  on with it through any node:
  - *The id names the node.* Over S3 it is `<UUID>.<node id>`. Over the
    native API the node stands behind the other fields, inside what is
    signed (I-NG15); a server from before reads such an id and ignores the
    node. An id without a node is no upload: who gave it was started again.
  - *The node that is asked* judges who asks, by what right, by which quota
    and rate, records the request, and stores the content of a part. It
    believes nobody about an identity, and passes none on.
  - *The node that has the upload* has the list of its parts, makes the
    object, and keeps the tries of its completion (ADR-047 R3-6). Four
    questions go to it (`UploadService`, on the data port, for nodes of the
    cluster only): look at the upload, add a part, complete, abort. It
    answers from its own memory and asks nobody, so there is one hop. What
    it says of the name and of who began the upload is sealed under the
    tenant's key (I-L7, I-Acc8), and so are the rights that go to it.
  - *If it does not answer*, the answer is "not available now" (503): it may
    come back with the upload. If it says that it has none, or is evicted,
    or the cluster has no such node, there is no such upload (404).
  - *Order* (I-V5). The two nodes tell each other their sequence with the
    completion. So the object comes after what the asked node acknowledged
    before, and before what it acknowledges next. The asked node answers
    once it has the object too, or after a moment without it.
  - *Quota* (I-T2). A part counts where the upload is. A part that takes
    the place of another counts by what it is longer.

For ViewStore: the analogous decision is "all of it persists"
since views aren't transient state. Architect's call; implementer
follows the same shape (one redb, two tables).

### D12. The row of a replaced object (rev 14)

**The defect.** When a name gets another object, the row of the object that
had it stays, on every node and for ever, and so do its references and its
bytes. That is so for each PUT over an existing key, each completed upload
over one, each rename over a file, and each flush of a file over POSIX,
which makes a new version. A write that loses to a later one of the same
name leaves its row, too.

**The row says so.** ADR-059 D1 has two kinds of objects without a name.
Those that never had one are acknowledged data, and nobody but the tenant
ends them. The others were ended by the tenant's own write. Until now no
row said which it is. When a node applies the entry that takes an object's
name away for another object, or whose object loses the name to a later write that is there already,
it notes in that object's row what has the name instead (`Node::replaced_by`). Every node does that
alike, from the log. The mark has no time, for a rename in the log has none. A write that met a directory is not marked:
nothing replaced it, and it never had a name, so it is the tenant's to end. It goes along in a base (§D6.2) and with the rows of a
split. Record version 7, store layout 8; an older store is refused at open, as in rev 8.

An object that is marked gets no name any more, also if its Create comes
again.

**Who removes it.** The leader of the row's shard, by a Delete in its log, the
same that a client's delete is. So the references are given up as there (I-C2),
read pins keep what they need (ADR-060), every node removes the row at the
same place in the log (I-V2), and a node of an earlier version does the same.
Nothing is freed here: the bytes leave with the sweeps of ADR-030 and ADR-005.

**When.** `KISEKI_REPLACED_KEEP_S` after this leader first saw the mark, by a
clock that only goes forward. A new leader begins anew, and so does a restart.
The default is the grace period of the chunks, and less than that is not
taken: a GET reads the name first and the row after it. Until then the tenant's admin can give the version a name, which
brings it back (ADR-059 D1), and the list of the objects without a name says which these are; who wants more time for that sets more.

- A node keeps the marked rows in an index of its own, so that nobody has to look through all
  rows. It is made from the rows, in the same batch.
- Before each Delete the leader asks whether there is a retention hold. While
  there is one, nothing leaves, as in the sweeps of the bytes. A hold that is
  acknowledged between that look and the Delete does not save that one row; its bytes stay.
- A namespace that keeps versions keeps them, and one that this node does not know may be such a one.
- Only rows of a shard that this node leads (`owner_of`), and none that no log wrote.
- At most 64 Deletes are on their way at once, and with them 10,000 chunks or one object. A round
  begins a fifth of the time after the last one ended, and at most a minute, and gives up after 64 failures.
  What waits is a gauge, `kiseki_replaced_objects_waiting`.

**What it costs.** For an object of *k* chunks one entry for the Delete and one
for each chunk, as for a client's delete. A change of a name waits for the
Deletes before it, as for those of clients (ADR-059 D7).

**What it does not do.** The references are given up by the process that sent
the Delete, after the row is gone. If it dies in between, or the log's leader changes and
the Delete gets no answer though it is in the log, or a chunk's entry fails, what was on its way keeps
a reference for good: 10,000 chunks at most, for the next Delete waits until those before it have given
theirs up (or one object, if it has more). That is so for a client's delete, too. Sending such a Delete again does not help: whoever
finds the row gone cannot tell its own Delete from another node's, and to give the references up twice would free bytes that
are in use.

*Later* is by the clocks of the nodes that took the writes, which may be 20 s apart (ADR-047
R3-3). Of two writes of a name within that time, the one that was acknowledged last can be the one that lost. That was so
before; but its row, which the admin could name again, leaves now.

A
write that the log refused leaves references without any row; that is another defect.

**A send that is repeated after all this.** A flush whose answer was lost, sent
again, finds its outcome or its row as evidence that it was made. If this node took a
base meanwhile, and the version was replaced and has left, there is neither. To say
that somebody else changed the file would have it made again, and write old bytes over newer ones. So:

- The version it was made from may still be there. It says what replaced it: this one, and then it was made; or another,
  and then it was not. If it is still the file's version, it was not made either.
- If that one has left too, the answer is an error that says that it is not known, and the server drops what it holds of the file.
  No later try would know more. For two minutes every COMMIT of the file says so, whoever asks, also if the server stored it for a reader or
  because it was old: several clients can have written some of it, and the server cannot tell them apart. So a client can hear it that lost
  nothing. The verifier stays: with another one an NFS client sends its writes again, and
  our mount too, over what others made of the file since. (Rev 15, 2026-12-31: that holds for two to three minutes. After them
  the server, which looks once a minute, renews the verifier, once for all such files, and all clients send again what they hold. A client can have been held back until then, for a quota (ADR-025, Q4), and was told that all is stored, though it may be lost. Nobody
  had told it that its writes are stable, so to have them take effect late is allowed, and to lose them without a word is not.)
- If no base of the shard that it was sent to came here since, this node has judged all its entries itself, and no outcome
  means that the log does not have it. If it was sent to a second shard, after a split or a merge, that holds only if no base came of any.

A completed upload is the same (ADR-047 R3-6): without a row, and with a base of its shard since it was first
sent, it is not known whether it was in the log. It is not a new write then: that would take the name from what replaced it. The client
is told that the outcome is not known, until it aborts the upload or that is given up. The upload goes together with what
is known of its tries, and not before the last of them is decided. This was
wrong before D12 too, if a client had deleted the object in between.

**Alternatives.** *Everything without a name leaves:* it would end objects that
the tenant did not end. *The hydrator removes the row at once when the name moves:*
a GET that has the old id would find nothing, and no one node would be there to
give up the references. *The writer of the new object deletes the old one:*
it would be lost with the writer, and a writer cannot tell what an intent
will replace once it gets into the log.

## Invariants

These get added to `specs/invariants.md` (status `Proposed` until
the implementation lands, then `Confirmed`):

- **I-CP1**: A persistent `CompositionStore` advances
  `meta.last_applied_seq` only as part of the same redb transaction
  that applies the corresponding state changes (or no-ops, see
  I-CP6). Crash between batches loses at most one batch's worth of
  work; on restart the hydrator resumes from the durably-committed
  `last_applied_seq + 1`.

- **I-CP2**: At most one composition hydrator runs per node at any
  time. Enforced by the runtime spawn; any second hydrator would be
  serialized by redb's single-writer transaction model and is
  considered an operator error.

- **I-CP3**: A persistent store record is always
  `[1 byte: schema_version][postcard payload]`. Decoders that see a
  version they don't recognize return `SchemaTooNew` rather than
  crashing or interpreting the payload as a different schema.

- **I-CP4**: The gateway's read path looks up compositions through
  the persistent store's LRU cache; cache hits do not acquire the
  redb transaction. Cache invalidation happens inside the same
  critical section as the redb commit, so a cache hit always
  reflects state at-or-after the last commit.

- **I-CP5**: When the openraft log compaction window advances past
  `meta.last_applied_seq`, the hydrator detects the gap (see
  §D6.3's sequence-comparison rule) and enters halt mode: emits
  one throttled `tracing::error!` per minute, sets
  `kiseki_composition_hydrator_stalled = 1`, and stops polling.
  Existing reads continue to be served from the persistent store
  (compositions created before compaction stay reachable). The
  operator's recovery action is to drop the node's metadata redbs
  and restart; the persistent store re-hydrates from the next
  openraft snapshot. Until the deferred snapshot-bundle ADR lands,
  this is the only correct behavior.

- **I-CP6**: The hydrator advances `last_applied_seq` past delta
  `D` if and only if one of:
  (a) the apply method returned `Ok` (state mutation succeeded);
  (b) `D` is structurally un-applyable (bad payload length, unknown
       OperationType, decode error, a payload that is not sealed) or
       its tenant was crypto-shredded — this is a *permanent skip*,
       advances + warns + emits
       `kiseki_composition_hydrator_skip_total{reason}`;
  (c) `D` is intentionally a no-op for the hydrator
       (Finalize today) — silent advance.

  A *transient skip* (e.g. `update_at` returning
  `CompositionNotFound`, `create_at` returning
  `NamespaceNotFound`, a key that is not available, a payload that does
  not authenticate under this node's keys, a note on rights of a later
  version, ADR-059 D5) does **not** advance — the hydrator
  retries on the next poll. After
  `KISEKI_HYDRATOR_TRANSIENT_RETRIES` consecutive transient skips
  (default 100, ≈ 10 s at 100 ms poll), the hydrator alarms via
  `kiseki_composition_hydrator_stalled` and keeps retrying; it does
  not advance past `D` (rev 5; I-CP6 as amended 2026-12-15).

  This invariant addresses adversary F-1: under in-memory state
  the no-advance-on-error semantic was implicit and self-healing;
  under persistence, the hydrator must distinguish so a transient
  upstream condition (e.g. namespace not yet replicated to this
  node) doesn't permanently lose deltas.

- **I-CP9** (rev 3, 2026-05-05): When the persistent
  `CompositionStore` runs in write-behind mode (any non-zero
  `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS`), every `put` /
  `bind_name` MUST insert into the in-memory overlay *before*
  enqueuing the change for the redb drainer, and every `get` /
  `lookup_name` MUST consult the overlay before falling through
  to redb. Violating this ordering re-introduces the read-after-
  write race that the rev-1/2 synchronous path implicitly
  prevented. Enforcement: a single `apply_overlay` helper is the
  only mutation entrypoint; tests assert that a `put` followed by
  a `get` on the same handle returns the just-written value even
  while the drainer queue is non-empty.

## Alternatives considered

### A1. Compositions live inside the per-shard Raft state machine

The shape that the existing `cluster_chunk_state` table uses: every
composition write goes through Raft consensus, fully replicated and
snapshotted automatically. Compositions become a peer of
chunk-state in the openraft state machine.

**Rejected** because:
- Doubles the Raft proposal cost per S3 PUT (one for chunk-state,
  one for composition).
- Breaks the existing data flow where the gateway writes compositions
  *before* emitting a delta to the log (ADR-032's lock-then-emit
  pattern). Inverting that ordering is invasive across multiple
  modules.
- The existing in-memory `CompositionStore` is independent of Raft
  consensus, which is correct: compositions are *derived* from
  deltas, not first-class Raft state. Persistence shouldn't change
  the model.

### A2. SQLite instead of redb

SQLite has the same single-writer / multi-reader model and richer
query support. Rejected because:
- Adds a new dependency (`rusqlite`) where redb is already in the
  workspace.
- The query needs are trivial — primary-key lookup + a single
  meta-key — and don't justify a query language.
- redb's API is closer to the workspace style.

### A3. Defer item 3 (snapshot integration) entirely

Implement persistent stores (item 2) without the snapshot story.
**Rejected** because the snapshot story is what makes the design
defensible for a long-running cluster. Even if compaction isn't
enabled today, designing without it means a future ADR has to
re-litigate the storage layout and the lock semantics. Capturing
D6.2 as a deferred follow-up keeps the path forward visible.

### A4. Bundle the redb file in the snapshot today (eager)

Don't wait for compaction; always bundle. **Rejected** for now
because it adds protocol surface (snapshot transport + atomic
rename) without solving a problem that exists today. D6.1 works
correctly under the current "snapshots include all deltas"
behavior. When compaction lands, D6.2 takes over. This is a "ship
the small change first, layer in complexity when needed" call.

## Consequences

### Positive

- 1 GB compositions/node ≈ 3.5 M records → fits comfortably; 10 GB
  is feasible for very-large clusters. Persistent state takes the
  in-memory wall off the table.
- Restart hydration cost paid once at first-upgrade; subsequent
  restarts pay only the meta-key read + cache warm-up.
- Late-joining nodes work today (D6.1) and will keep working when
  compaction lands (D6.2).
- The 1-second gateway read retry from Phase 16f stays load-bearing
  but doesn't grow — persistent storage doesn't change the
  hydrator's poll cadence.

### Negative

- Single-writer constraint: the hydrator is the bottleneck for
  composition application. Post-#212 the loop drains while busy
  (no inter-window sleep mid-backlog) and post-#231 the window is
  `KISEKI_HYDRATOR_BATCH` (default 4000) deltas per atomic
  commit+fsync — measured ~78k deltas/sec catch-up on local NVMe.
  If a future workload exceeds it, the hydrator can be sharded by
  composition_id-prefix.
- Read-after-write on the leader pays ~125 ms p99 from the polling
  delay. Documented; absorbed by the gateway retry.
- A schema breaking change forces a node restart with the upgrade
  path. Documented in D8.

### Neutral

- The in-memory `CompositionStore` stays as the test-fixture default
  and the single-node-no-`KISEKI_DATA_DIR` fallback.

## Open questions / future work

1. **Compaction-aware snapshot bundle (D6.2)**. ADR-XXX, deferred
   until openraft log compaction is enabled. Implementer should
   wire D6.3's self-defense check now so the failure mode is
   explicit when compaction lands.

2. **Cross-tenant namespace replication**. Same architectural shape
   as compositions (per-tenant `Namespace` records that today are
   bootstrap-only). Phase 18 territory; the persistent
   `CompositionStore`'s `namespaces` table should be designed with
   this in mind (column reserved, not yet populated).

3. **ViewStore is symmetric to CompositionStore but its update
   surface is different** (view watermarks advance per delta, not
   per record). ADR-040 covers the storage layout; the view
   stream-processor's interaction with the persistent layer is
   spelled out in `kiseki-view`'s implementation, not here.

4. **Per-shard hydrator** (when ADR-033 multi-shard topology lands
   in production): one hydrator per shard, each with its own
   `last_applied_seq`. The redb encoding pre-supports this — the
   meta keys can be namespaced as `meta.<shard_id>.last_applied_seq`.

## Adversary review

**Rev 1 review** completed at
`specs/findings/adr-040-adversary-review.md` (commit `a6eec3c`).
Verdict: 3 Critical + 4 High findings (F-1..F-7) blocked
implementation pending revision. **Rev 2 (this revision)**
addresses all seven inline:

| Finding | Severity | Resolution |
|---|---|---|
| F-1 (silent advance past failed Updates) | Critical | §D5.1 transient/permanent skip algorithm; new I-CP6 |
| F-2 (SequenceNumber vs log_index conflation) | Critical | §D5 drops `last_applied_log_index` |
| F-3 (no API for earliest_visible_seq) | Critical | §D6.3 sequence-comparison gap detection (no new API) |
| F-4 (RYW retry budget invisible) | High | §D7 configurable budget + 2 metrics |
| F-5 (typed error placement) | High | §D8.1 `PersistentStoreError` enum |
| F-6 (no observability) | High | §D10 13 metrics specified |
| F-7 (namespaces/multiparts scope) | High | §D11 only `compositions` is persisted |

Six Medium / four Low findings (F-8..F-17) are deferred to
implementation review (auditor + post-impl adversary pass) per
the rev 1 reviewer's recommendation; they don't block the
architect-to-implementer handoff.

**Standing implementation-review concerns** (these are guidance
for the auditor + post-impl adversary, not blockers for the
architect handoff):

1. **Cache-coherence under concurrent reads + writes**. D3 claims
   "the hydrator updates the cache after the txn commits, in the
   same critical section." Verify the implementation actually holds
   *both* the std::sync::Mutex<Database> and the
   std::sync::Mutex<LruCache> simultaneously during the commit-and-
   update window. If they're acquired sequentially, a reader can
   slip between commit and cache-update and observe a stale cached
   value after the txn committed a new one.

2. **Hydrator restart between commit and cache update**. Same
   window as concern 1 but with a different observer: a *new*
   hydrator started after the crash. It reads `last_applied_seq`
   from the (now-committed) redb and resumes — which is correct
   because the cache is fresh on a fresh process. No real risk.

3. **Two hydrators racing at startup**. D7 says "the runtime is
   the gate," but a misconfigured operator running two server
   processes against the same `KISEKI_DATA_DIR` would have two
   hydrators. redb's `WriteTransaction::begin_write` is exclusive,
   so the second blocks indefinitely; document this as the
   operator-error symptom.

4. **`install_snapshot` mid-poll**. The hydrator is mid-batch when
   openraft installs a snapshot that replaces `inner.deltas`. The
   hydrator's view of the log shifts under it. `read_deltas` is
   transactional inside the state machine, but between calls the
   set of deltas can change. Verify the hydrator handles either:
   (a) deltas it expected to see disappearing, or
   (b) the visible delta range jumping forward.
   D6.3 adds the self-defense check for case (b); case (a) doesn't
   happen under D6.1 (snapshots include the full history).

5. **Postcard non-determinism**. Postcard's encoding is
   deterministic for `Serialize` types whose field order is
   stable. `Composition` derives `Serialize` and its fields are
   declared in a fixed order. Verify no `HashMap`/`HashSet` fields
   exist (those don't postcard-determinismize). If they do, switch
   to `BTreeMap`/`BTreeSet` or use a deterministic-postcard
   wrapper.

6. **The "hydrator is the only writer" rule vs. snapshot install**.
   D6.2 has the snapshot install staging-rename into place, which
   *replaces* the redb file under the running hydrator. The
   hydrator's open `Database` handle becomes stale. Resolution:
   the snapshot install must (a) signal the hydrator to pause via
   a `tokio::sync::watch` channel, (b) wait for the hydrator's
   current poll to finish, (c) close the hydrator's database
   handle, (d) atomic-rename, (e) reopen, (f) signal resume. This
   is non-trivial; capture as a precondition for the D6.2 ADR
   rather than inflate ADR-040.

The implementer takes the adversary's findings, addresses them in
the implementation, and the auditor verifies the addressed concerns
match the spec at gate 2.

## Amendment (2027-01-02): a node without the rows asks a member (`I-N11`)

**Status of amendment**: decided 2027-01-02, **not built** (Phase 32, steps 11 to 14, 17 and 18 of `specs/implementation/phase-32-order.md`). Until then: the composition store of every node has the rows of every shard, and a read is answered from them.

- **Who has rows.** The members of a shard, and nobody else (`I-L18`). There is still one hydrator for each shard that is here.
- **One way to the rows.** What meets the floor of a read and what reads the rows become one call, which gives rows together with the positions at which they are true. It has two forms: this node's store, and the question to a member.
  Nothing in the gateway reads the store past it.
- **The member meets the floor,** always the stronger one of `I-V3`, and answers only from a replica that is open, has not halted and is not being removed (a proven function decides). A node that is no member says so,
  which is never read as "no such row". A node that was asked asks nobody else.
- **With every row goes the place of its chunks,** and a reader goes by that place. What a node would compute differs between nodes that began before and after the cluster grew (ADR-005).
- **With every answer goes the member's clock** (ADR-047, amendment of the same day).
- **Rows go as they are stored,** names and attributes sealed (§D1.1). Only nodes of the cluster are heard, and both sides check the tenant.
- **Base transfer** (§D6.2) is unchanged: a new member gets its base from one of the others. It is how a seat moves, and no longer how every node comes to have every shard.
- **A replica that left** is removed with its rows, by the shard's keys, in batches (ADR-035).
