# ADR-047: Decoupled Write Acknowledgment — Quorum-Durable Intent + Perspective Sequencing + Async Raft Ordering

**Status**: Accepted (2026-12-15). Rev-2 2026-05-29 resolved adversary gate-1; built per `specs/implementation/enforcement-parity.md` (34 files, 7 integration tests); gate-2 (implementation mode) still owed. Accepted against `specs/theorem.md`, whose truth now includes this ADR's intent set (D2b, D5; §7 G5). Relaxes the synchronous-commit-before-ack form of **I-L2** and **I-CS1** (both `Proposed (rev 2026-05-29)`). Gate-1: `specs/findings/2026-05-29-adv-gate1-adr047-decoupled-write-ack.md`. Resolutions in Rev-2 below.

## Problem

The write path acks only after the **synchronous Raft consensus round** (commit + apply) of the composition delta. Measured on GCP (default profile, EC-4+2, 6-shard, #137 binaries, 64 KB): native put-heavy ≈ **1,595 op/s aggregate — ~2 % of the 64 KiB target**. Per-write cost decomposes to ~12 ms EC fan-out (`chunk_write`) + ~7.65 ms Raft round (`raft_commit`), **sequential, on the ack path**. The Raft round does not shard-scale throughput: single-ingress forward funnel, per-op consensus, and a cluster-wide (not shard-local) EC fan-out.

**Root cause (the conflation):** EC/replication (*data durability*) and Raft (*metadata ordering*) were billed as one "synchronous write cost." They are orthogonal. Data durability is the **floor** (don't lose bytes). Metadata ordering is **consistency** (single global order). Synchronous-Raft-commit-before-ack is **stricter than no-loss requires** — it puts the ordering consensus on the latency-critical path when only the durability quorum must be.

## Decision

**The ack is gated solely on the quorum-durable floor (data AND metadata on `min_acks`) plus an ingress-assigned perspective sequence. Raft provides the total order and reader visibility asynchronously, recoverable by replaying the quorum-durable intent.** No acknowledged write is ever lost.

### 1. Perspective sequence (the order, assigned at ingress)
Every write is stamped at ingress (on *any* node) with a **perspective-seq** = HLC `(physical_ms, logical, node_id)`, globally total-orderable. It is carried in the intent and is the sole determinant of the eventual Raft apply order (deterministic last-writer-wins on the same name). This reuses the existing `DeltaTimestamp`/HLC; ingress updates its HLC on intent receipt (standard HLC merge) to bound skew.

### 2. Quorum-durable intent (the floor — data **and** metadata)
- **Data**: chunks EC/replicated to `min_acks` per the pool durability strategy — the existing **I-L5** floor (group-commit allowed).
- **Metadata**: the composition delta `{perspective_seq, tenant, namespace, name, chunk_ids, op_type, client_idempotency_key, inline_payload?}` is written **leaderless to a quorum (`min_acks` of the shard's RF)** of a per-shard **intent store** — a durable structure *alongside* the Raft log, NOT a Raft consensus entry.
- **Ack fires when both are `min_acks`-durable.** No consensus round, no forward-to-leader on the ack path.

### 3. Async perspective-ordered apply (the order + visibility)
The shard leader runs a committer that:
1. Gathers pending intents (its own + a quorum's) and computes a **stability watermark `W`** = the highest perspective-seq such that *every* replica in the quorum has reported it holds no un-incorporated intent with seq < W (per-replica `next_pending_seq` low-water-mark gossip on the existing heartbeat).
2. Orders all intents with seq ≤ W by perspective-seq, appends them **into the Raft log** (the canonical total order, **I-L1**), commits + applies (hydration → reader visibility), then prunes incorporated intents from the intent store.

Apply (hence visibility) is **off the ack path**; it lags by at most the stability window (bounded-stale per **I-CS2**). The watermark is what prevents a late, lower-seq intent from forcing a rollback of already-visible state.

### 4. Recovery (no loss, no rollback)
On crash / leader election the new leader runs an **intent-recovery gather**: a quorum read of the per-shard intent store reconstructs all pending intents (an intent acked on `min_acks` is seen because the new leader's quorum overlaps the intent's quorum by ≥1 with RF-3/`min_acks`=2), re-derives W, and resumes §3. Already-applied entries are in the Raft log (durable, ordered); pending intents are replayed in perspective order. No acked write is lost; no applied (visible) write is rolled back.

### 5. Idempotency
Dedup is keyed on the **client `idempotency_key`** (stable across retries and re-ingress on a different node — the server-assigned perspective-seq is NOT used for dedup because it differs per ingress). Enforced at intent-write (quorum rejects a duplicate key, returns the in-flight/first result) and again at apply (leader skips a seen key).

### 6. Per-protocol read semantics (visibility vs ack)
- **S3 / object**: eventually consistent reads within the I-CS2 staleness bound; a GET before apply may 404 (acceptable, matches the S3 contract). Read-your-writes via routing on the client-held perspective-seq.
- **POSIX / NFS / FUSE (close-to-open, ADR-013)**: read-after-close MUST see the write. ~~The read path therefore **resolves pending intents**: a name lookup that misses the applied composition store consults the per-shard intent store for the latest pending intent for that name. close-to-open is preserved without forcing synchronous apply.~~ **Superseded by Rev-2 F-3** (struck 2026-12-15; the original text was left standing when F-3 decided the opposite): these surfaces apply **synchronously** — `close()` / `CommitStream` returns only once the write is applied — so close-to-open holds without any pending-intent read, and the intent set is empty at every POSIX acknowledgement (`specs/theorem.md` D5).

### 7. Per-class handling (the 100-node walkthrough)
| class | data floor | metadata floor | scales by |
|---|---|---|---|
| meta (every write) | — | delta intent on `min_acks` + seq | shard (≤64) |
| small (inline ≤4 KB per ADR-006 as written; superseded to **16 KB default / 64 KB ceiling** by ADR-024/030 — see ADR-006 amendment 2026-12-14) | = metadata (bytes ride the delta) | one intent on `min_acks` + seq | shard (≤64) |
| chunk-EC (large) | chunks on `min_acks` (EC, all nodes) | one delta intent on `min_acks` + seq | **node (all 100)** |

## The four safety obligations (gate-1 must verify each)
- **O1** — perspective-seq = HLC gives a deterministic global order + LWW; no split-brain even with leaderless intent. *(Depends on §1 skew bound + §3 stability watermark.)*
- **O2** — a quorum-durable intent survives leader election. *(Depends on §4 intent-recovery gather + `min_acks` quorum overlap.)*
- **O3** — crash/retry idempotency. *(Depends on §5 client-key dedup.)*
- **O4** — `min_acks` ≥ 2 (meta RF-3) and the EC `min_acks` each tolerate ≥1 failure before ack. *(Inherits the I-L5 page-cache/flush-window caveat for correlated power loss.)*

## Alternatives considered
- **Per-namespace CP-vs-AP consistency switch** — rejected: wrong axis (implies "AP namespaces accept loss"); the floor is universal no-loss.
- **W1 batched Raft commit (ADR-046)** — rejected/measured-flat: amortizes a round openraft already amortizes; keeps the consensus on the ack path.
- **Status quo (synchronous commit before ack)** — the over-strict baseline; does not shard-scale.

## Risks (for adversary gate-1)
1. Stability-watermark **liveness**: a slow/silent replica stalls W → apply stalls → unbounded visibility lag.
2. **Intent store is a new durable format** — same rolling-upgrade hazard as ADR-046 gate-1 C1 (mixed-version decode).
3. HLC **clock skew** picking the wrong LWW winner (deterministic but incorrect).
4. POSIX close-to-open **pending-intent read** correctness + cost.
5. Leaderless intent write vs **Raft single-writer** safety — the intent store ↔ Raft log relationship.
6. Intent **GC / unbounded accumulation** under apply lag.
7. I-NG2/I-NG16 **commit-on-close atomicity** semantics under async apply (visible-after-apply, not visible-after-Ok).

## Rollout
Pre-production rollout: decoupled-ack is THE write path for async-eligible surfaces (S3, Native) — no capability gate. POSIX surfaces (NFS, FUSE) keep the synchronous semantic via `WriteSurface::is_async_ack_eligible` (ADR-013/014), which is a real per-surface contract, not a back-compat flag. Observability: `intent_pending_total`, `apply_lag_seconds`, `stability_watermark_seq`.

> **2026-05-30 rip note.** The capability gate (`KISEKI_DECOUPLED_ACK` env + `DecoupledAckEnabled` cluster capability) was removed before any production deploy. Kiseki is pre-production; no migration is owed. Single-node `MemShardStore` / `PersistentShardStore` collapse `put_intent_and_fan` to a synchronous local append (`min_acks = 1` = one local copy); multi-node `RaftShardStore` does the real quorum intent-write. On a non-durable intent-store open the shard creation now PANICs (F-P5b-rpc-1: a non-durable acked intent would lose data — no silent degrade). The gateway no longer falls back to the synchronous emit on `put_intent_and_fan` failure; the error propagates to the client.

## Consequences
- **I-L2 / I-CS1 revised** (done, marked Proposed) to the quorum-durable floor + async ordering.
- New per-shard **intent store** (durable, quorum-replicated) alongside the Raft log; new async committer; leader-election intent-recovery.
- Read path: synchronous-apply on POSIX surfaces (Rev-2 F-3; the pending-intent resolution first proposed in §6 is withdrawn) / bounded-stale on S3, object and native (I-CS2).
- I-NG2/I-NG16 must be restated: CommitStream `Ok` = quorum-durable intent (no loss); visibility = post-apply (bounded-stale).

## Rev-2 (2026-05-29) — adversary gate-1 resolutions

Gate-1 returned 3C + 1H + 3M, all accepted. Resolutions:

**F-1 (watermark liveness) — majority, not all.** §3 step 1 amended: W advances on a **majority** low-water-mark (mirrors Raft commit-on-majority). A replica lagging > `T_watermark` is excluded from the watermark set and catches up via normal replication — it never stalls apply. Apply lag is bounded by backpressure (F-6 cap).

**F-2 (intent↔log crash consistency) — idempotent re-incorporation; prune is advisory.** Each Raft entry records `incorporated_seqs`. On recovery, a pending intent whose seq ≤ the log's `max_incorporated_seq` for that key is **dropped, not re-applied**. Pruning the intent store is an optimization derivable from the log — never a correctness dependency. The §5 dedup index is part of the replicated state machine (durable, snapshot-included), so a duplicate `idempotency_key` is skipped deterministically on every replica and on replay.

**F-3 (POSIX close-to-open) — per-SURFACE split (the design verdict).** Async-apply and POSIX close-to-open are irreconcilable, so the relaxation is **scoped by protocol surface, by each protocol's own consistency contract — not an arbitrary per-namespace knob**:
- **S3 / object / native**: async-apply; reads bounded-stale within I-CS2; read-your-writes via the client-held perspective-seq.
- **POSIX / NFS / FUSE**: **synchronous-apply** — `close()`/CommitStream blocks until the intent is applied (visible) on the owning shard, preserving close-to-open (ADR-013). These surfaces keep the strict path and do **not** get the write-ack relaxation (they still benefit from #137 + EC/Raft parallelization, just not the async ack).

This split is the decision of record here; it is cross-referenced into **ADR-013** (POSIX: synchronous-apply required) and **ADR-014** (S3: async/bounded-stale permitted), and the invariants carry a per-surface qualifier (I-CS1, I-NG2). See "Follow-ups" below.

**F-4 (mixed-version format) — N/A pre-production.** The capability gate was retired (2026-05-30 rip): kiseki is pre-production and no node fleet predates the intent-store format. Decoupled-ack is THE async-surface write path; there is nothing to flip off. Snapshots still include the dedup index + un-incorporated intents.

**O1 skew** — max-skew bound `B`: an intent whose `physical_ms` exceeds local HLC by > B is clamped (logical-extended) + alerted; a node beyond B (NTP failure) is fenced from ingress.
**O2 recovery** — the new leader completes intent-recovery (quorum gather + W re-derivation) **before** resuming apply; openraft leadership is necessary, not sufficient. Election concurrent with a membership change gathers from the intersection of old+new config quorums; no apply until the config is stable.
**O3 dedup** — keyed on client `idempotency_key`, durable + replicated (per F-2); the double-fan-out's data side is absorbed by content-addressed chunk dedup (identical `chunk_id`).
**O4 intent durability** — the metadata intent follows the pool durability strategy + the I-L5 group-commit window by default (page-cache on `min_acks`; correlated-power-loss window = `KISEKI_CHUNK_FLUSH_INTERVAL_MS`); POSIX/synchronous surfaces and stricter pools use `sync_per_write=true`. Disclosed identically to I-L5.

### Follow-ups (tracked)
1. **ADR-013** amendment — POSIX/NFS/FUSE require synchronous-apply (close-to-open); record the per-surface split.
2. **ADR-014** amendment — S3/object async/bounded-stale permitted (matches the S3 contract).
3. **Invariant restates** — I-NG2/I-NG16 (CommitStream `Ok` = durable; visibility = post-apply within I-CS2); I-CS1 per-surface qualifier; I-CS3 ("per-site CP" wording, now stale); ADR-032 §write-path + ADR-026 (describe the current synchronous-only mandate — note the relaxation).
4. **Build phase** — intent store (durable, quorum-replicated, format-versioned), majority-watermark committer, idempotent re-incorporation, intent-recovery on election, per-surface read path (POSIX sync-apply / S3 bounded-stale ~~+ pending-intent resolve~~ — struck 2026-12-15, owner: it contradicts §6, which withdrew pending-intent resolution; read-your-writes is served through `I-V5`), observability (`intent_pending_*`, `apply_lag_seconds`, `stability_watermark_seq`). (No capability gate — see 2026-05-30 rip note above.)
5. **Adversary gate-2** (implementation mode) once code exists.

## Rev-3 (2026-12-24): one log entry per acknowledged write (`I-L16`)

**Status:** architect default; the owner may reverse it. It replaces the dedup window of the committer redesign
(`specs/escalations/2026-05-29-adr047-committer-redesign.md`, PART 8, Finding AA). F-2 asked for a durable, replicated
answer to "is this intent in the log already?". The code answers from the last 60 s or 100,000 entries and guesses
beyond that. The guess can drop an acknowledged write, apply one twice, and block every read barrier of a shard
(`specs/escalations/2026-12-22-late-and-stale-intents-vs-deletes-and-failed-writes.md`, items 2, 4, 7 and 8).

**What this section settles, and what it does not.** `theorem.md` D2b names two ways in which incorporation is
idempotent: a sequence that the log already holds is dropped, and a client's retry is recognised by its key. This
section settles the first. The second is ADR-042 §8 and `I-NG5`: not changed here, and not built. Until it is, a retry
is a write of its own, and stores ignore the client's key. *Amended 2026-12-25 (`theorem.md` §7 G49):* `theorem.md` names
one identity only, the sequence. What a client's key adds is `I-NG5`'s, not `I-L16`'s.

### R3-0. A sequence is used once
The sequence is what a write is recognised by, so a node must never mint one twice. Its clock is in memory only and
starts from the wall clock, so a restart after the clock was set back, or while the clock was ahead of the wall, mints
sequences again.
- The node counts its starts durably, once per start, before it serves. The low 12 bits of the `logical` part of every
  sequence are that count, and the 20 bits above them count within a millisecond. Two starts therefore never mint the
  same sequence. A node without a count yet begins at a random one.
- *Limits:* the count comes round after 4,096 starts, a wiped node has a chance of 1 in 4,096 to draw a count it had,
  and a data directory restored from a backup repeats counts: delete the file `starts` after a restore. Each of them
  also needs the clock to come by the same millisecond and count again.
- A token that a client presents (`I-V5`) raises the clock to its millisecond and count, so the write that follows has a
  higher sequence. It does not move the time beyond the token's. A token may be at most 5 s ahead of max(wall
  clock, the highest applied `F + lag` of any shard on the node), so that after a correction of the clocks backwards a
  node takes back the tokens it gave.
- *Rejected:* a durable mark ahead of the clock, and a start from there. The node's first writes would then win over
  newer ones made through other nodes.
- A voter that holds another intent under the same sequence answers "not stored".

### R3-1. The settled floor
Each shard's state machine holds, in its snapshot too:
- **`F`**, a perspective sequence. Every sequence at or below `F` is in the log, or was never acknowledged and never
  will be.
- **`S`**, the exact set of the sequences above `F` that are in the log.

An incorporation of sequence `s` is a no-op when `s ≤ F` or `s ∈ S`. Otherwise it is appended and `s` joins `S`.
`F` only grows, and `S` drops what `F` passes. Nothing else leaves `S`: no time limit, no entry limit. The ancient
cutoff and the recovery filter are removed. An intent dropped because `s ≤ F` is counted
(`kiseki_log_intent_below_floor_total`). A voter that applies `SettleFloor` through the log and still has a pending
`s ≤ F'` that is not in `S` counts that separately and alarms: it would be a loss.

The snapshot format changes. A data directory from before this section is not supported (there are no installs): its
snapshot says nothing about what is in the log, and its old entries would be decided differently on replay.

### R3-2. The round that moves the floor
The shard leader runs it with its periodic intent pull (5 s), when the shard has pending intents, a non-empty `S`,
or a voter whose promise is above `F`, and only while its applied membership is not joint. `N` is the number of
voters. `a` is the shard's `min_acks`: part of its replicated state, set once and never changed. The shard's first
leader proposes max(its own `KISEKI_MIN_ACKS`, a majority of the voters the shard is placed on, but of 3 at most), once
the shard has that many voters, and the first value in the log stays. (A majority of more than 3 could not be reached
any more after a drain, which leaves 3 voters. The drain in turn leaves at least `a`.) From then on the leader and every ingress node use that value, not their environment.
1. The leader picks `F'` = (the highest value that the wall clocks of a majority of the voters have reached, as they
   reported them with the last pull) − `lag` (10 s), or, if that is more, the
   highest sequence that so many voters have promised to refuse that the others are too few to acknowledge it. Every pull brings the wall clocks back, also when no floor moves, so
   a new leader has them after its first one. If `F' ≤ F` there is no round.
2. Each voter raises its **promise** to `max(promise, F', its own applied F)` and syncs it, and only then reads its
   pending set and returns it. Both happen under the lock that a put takes.
3. The leader needs answers from `T = max(N − a + 1, majority)` **complete** voters (R3-3), or from all `N`, complete
   or not: under F2 a voter that stored an acknowledged `s` still has it. The leader answers too. It incorporates
   every returned intent with `s ≤ F'`, in ascending order.
4. Once its own state machine has every one of them (`s ∈ S` or `s ≤ F`), it proposes
   `SettleFloor { F', membership log id }`. The state machine applies it only if its last applied membership has that
   log id. A finished proposal is not enough: a shard in maintenance refuses the batch.

An ingress node never acknowledges with fewer than `a` copies, nor with fewer than a majority of the voters it has
applied (`intent_quorum_met`, as today), and with none as long as it has not applied the shard's `a`. So a shard with
fewer voters than `a` acknowledges no intents, and a set `A` has `a` members however old the ingress node's view is.
`a` is at least 2 for a shard with more than one voter; one created with `a = 1` does not grow. The view
that a sealed voter gave counts as its answer if it was complete then, as long as the seal is there: it acknowledges
nothing meanwhile. It does not stand in for the promise of step 2, because the seal of a voter that stays is lifted (R3-9).

**Why it is safe.** Let `s ≤ F'` be acknowledged by a set `A` of at least `a` voters. `a + T > N`, so some complete `v` is
in both `A` and the answers. After its promise `v` acknowledges no `s ≤ F'`, so it stored `s` before. Its answer then
held `s`, unless it had pruned `s`, and a voter prunes only what is in the log (R3-5). Either way `s` is in the log
before `F'`.

### R3-3. What a voter may answer
- **An acknowledgement says that this intent is stored.** One the store did not keep is no copy. (Built 2026-12-24.)
- **The promise is checked on the acknowledging path only, and before anything else,** also before "this sequence is
  here already". A voter also refuses what is at or below the floor it has applied. That needs no write of its own. Restores by recovery, pull and seal are exempt from this and from the skew check: a
  new leader must be able to take an intent below its own promise.
- **The answer is per intent and carries the promise,** so one old intent does not refuse the puts sent with it.
- **A voter refuses a sequence more than 20 s ahead of max(its wall clock, the highest applied `F + lag` of any shard on
  the node).** This is O1's skew bound, checked where it holds for every node. Without it one fast node fills `S`. It is
  far more than a client's token may push a node's clock (5 s, `I-V5`), or one client could stop a node's writes. The
  floors count because a majority set them, and of any shard, because they push the node's clock for all: after a
  correction of the clocks backwards an idle shard would otherwise refuse everything.
- **A voter that may have lost its last writes is not complete.** Intents are synced every 100 ms (O4), so a power loss
  can take some that were counted. A process crash cannot. The store keeps the machine's boot id, the mark of a clean
  stop, and whether it is complete. When it opens, it settles all three in one durable write before the first put: the
  new boot id, no mark, and *incomplete* if the boot id is another one and there was no mark. A failed background sync
  makes it incomplete too. Each time it becomes incomplete it raises a number that it keeps with this. If it cannot
  store that, it acknowledges nothing.
- **A new store is complete if the shard's Raft log on the node is new as well.** Then the shard is new, or the voter
  lost its disk and does not vote (last point). A new store beside an older Raft log lost its intents: incomplete.
- **It is complete again** once a round has had answers from every other voter, and **every** intent in those answers,
  also those above `F'`, is in the log. The leader then tells it so, naming the number it answered under. Under any
  other number the voter ignores the message. The leader must have known the number *before* it asked: a voter that
  rebooted while the others were answering lost what it acknowledged after they had answered.
- **Election recovery and read barriers count complete voters too,** the same `T`, or all `N`. They end 0.2 s after `T`
  have answered: one machine without power must not hold up every barrier. Otherwise one voter
  that lost power and one that is cut off hide an acknowledged write from a barrier
  (`specs/escalations/2026-12-24-a-barrier-counts-a-voter-that-lost-its-last-writes.md`).
- **A voter that lost its disk does not vote,** and answers no request about intents. Its shard membership names another
  disk than it has, until the others have taken it out and in again. Nor does it stand for election before that
  (`2026-12-24-a-voter-that-lost-its-disk-still-votes.md`, "Design"). This section depends on it.

### R3-4. What an ingress node may count
- It counts a voter only if the voter is in its last **applied** membership, and only for `s` above the floor in that
  same applied state, not from Raft's metrics, which can be ahead of what is applied. A voter
  added after the round promised nothing, so without this rule two new voters could acknowledge an old `s`.
- A removed voter is sealed and gathered first. Built for the drain (I-V3, F2). The unsealed `remove_member` becomes
  private. One that does not answer is fenced by the others (R3-9).
- It mints the sequence after it has waited for the backlog, not before. The payload carries the sequence and is sealed
  above the log, so the wait becomes a call of its own that the gateway makes first.
- Applying `SettleFloor`, or a snapshot that carries `F`, merges `F + lag` into the node's clock. A node with a slow
  clock therefore follows the others.
  A put that is refused all the same answers 503. It is not sent again under a new sequence.

### R3-5. Pruning
A voter prunes `s` once its own state machine has `s ≤ F` or `s ∈ S`. It looks up its pending sequences in `S` instead
of copying `S`. An old intent no longer blocks the read barrier.

### R3-6. A multipart completion that is tried again
The upload keeps the sequence of its last try beside the composition id. The hydrator marks the upload when it applies
a Create of its object, or installs a shard base that has the row. A changed part clears all three, as it clears the id
today, and makes the next completion a new write. A completion or an abort of an upload that was tried before settles
that try first:
1. *Marked:* the write is in the log. The object is gone: success, it was deleted since. It is there and its parts are
   still held: success. It is there and a part is gone: refused, and the client is asked for the part again. An abort is
   refused, because the upload is complete.
2. *Not marked, sequence above the promise:* the next try sends the same intent under the same sequence, and R3-1
   recognises it, however late. The upload keeps the intent as it was sealed: sealed again it has other bytes, and a
   store that holds the first would take it for another write. An abort goes to 3.
3. *Not marked, sequence settled:* the node's own applied log has the sequence, or its floor has passed it. Wait until
   the hydrator has applied up to there, at most as long as a read waits, then answer 503. Marked by then: as 1. Still
   not marked: the try is not in the log and never will be, or a base replaced it that no longer has the row. A new try
   gets a new sequence and id, and an abort goes ahead.

**As built (2026-12-24).** The node asks only its own applied state, not its promise. A completion whose sequence is
between the two is sent again, the voters refuse it, and the client gets 503 until the floor has passed. An abort waits
as long as a read for its tries to be settled, then answers 503: that is usual in the first 10 s after a refused
completion, because the floor is that far behind the clocks. A shard without writes does not move its floor. So the
node of an abort asks the shard's leader to let the log decide on the sequence (`intent_give_up`). The leader notes it in
memory, and its rounds go on until the floor has passed it. The floor itself still comes from a majority of the clocks
(R3-2). The leader does not note a sequence that is less than 10 s old by its own clock. On a shard without writes an
abort therefore takes about 20 s and several requests. The node promises nothing itself: no leader would see the promise
of a learner, and with a fast clock the promise of a voter would refuse the writes of the others until their clocks are
there. A repeated completion that the shard refuses because its range has changed is given up in the same way.

A changed part does not make the upload forget its earlier tries. The next completion is a new write, but an abort still
has to settle all of them. If one of them is in the log, the abort answers 404 and the upload is gone. A later try with
other parts may still be open then, and can replace the object: the client asked for both. An upload that is complete or
unknown answers 404 `NoSuchUpload`. If the upload changed between settling the last try and holding the row, the
completion is refused with 503.

**The position a hydrator gives is the last thing it does with a batch,** or with a shard base: after the marks, the
drained rows and the read cache. The stored position is ahead of that while the batch is synced. Who waits for a position
(a barrier, a try that is settled) waits for the given one. A hydrator that is created again in the same process goes on
from there too, and applies again what the one before it stored and did not give. **This relies on the store:** to apply a
batch twice is not the same as once if an entry of it was refused for something that a later one removes. Fjall takes no
commit after a failed sync until the process starts again, so it does not happen today. A store that does has to give up
the batch, not only its position.

**Order.** A completion that is tried again is one operation, from its first request to its answer. It has the sequence of
the first try. If the same name was written in between, that write is the later one and stays, although the completion is
answered with success after it.

The mark is looked at in the step that would hold the row again, so a row whose delta has been applied is not held.

### R3-7. Order
Each batch is ascending in `s`. The state machine checks it and refuses a batch that is not. A later batch can carry a
smaller `s`. `I-L16` asks for the order of the intents incorporated together, and last-writer-wins by `s` settles names
(§3).

**As built (2026-12-24).** The check compares neighbours (`intent_follows`), and whether an intent enters is one decision
(`intent_enters`). Both are proven functions in `shard_kernel.rs`, and the bridge `bridge_I_L16` derives the first
two lines of the lemma from them. The third, that a retired shard has no intents, is a premise. A batch out of order is refused whole, on every replica, and logged as an error. The committer sorts what it sends,
so a refusal means that the leader has a defect. It is then refused again on every tick, and the shard incorporates
nothing until that is repaired. A wrong order would be there for good.

### R3-8. Retiring a shard
Merge is refused today. **Split is not:** it moves the upper half of a shard that holds only namespace creations, and
an intent acknowledged just before it can be incorporated on the wrong side. ADR-033 §3a says how a split will stop
the voters first, for the half that moves. That is not built (#338, `I-L17`), and until it is,
`I-L16` stayed WIRED. (*Since 2026-12-25 it is built:* ADR-033 §3a for the split, ADR-034 §2a for the merge. The cut waits
until the voters acknowledge nothing more for the range that goes and the log has what they held, `Cutting::due`.) `SplitShard` was not refused in the meantime, as an earlier version of this section had it:
it would take away what `I-L15` is tested with, for a gap that is there today, that only a shard without data has, and
that no installation can meet.

### R3-9. Removing a voter that does not answer
ADR-035 §3 removes a failed node without its participation. A voter `D` cannot simply be removed: a write acknowledged
by `D` and one other voter would be on one of the voters that are left, and the overlap (R3-2) would miss it. But every
acknowledgement that counts `D` also counts another voter, because it needs a majority of at least two. So the others
can end `D`'s part. If `D` has not sealed itself within 3 s, the leader does this:
1. It asks **every other voter**, itself included, for its view. All must answer and be complete (R3-3), or it stops
   here: the barrier of step 3 could fail, and a fence that leads to no removal only takes away copies that `D` may still
   give to others.
2. It asks them all to *fence* `D`: each notes `D` durably and then says so. All must.
3. The removal goes on as after a seal: a recovery round that begins now, and a barrier, bring everything acknowledged
   into the log. The round does not count `D`: it may answer, and store a copy after that. Then the membership changes,
   if it is still the one that was asked.

**Every answer to a put names the voters that the answering one has fenced,** read after the put is stored. An ingress
node does not count the copy of a voter that any answer for the write names, whichever came first, and also if the
copy is its own.

**The fence lies beside the Raft log,** not beside the intent store, which may be on another disk: a voter that loses
its intents goes on voting, and must still name `D`. It stays when `D` is removed, because `D` can come back with the old
membership and acknowledge with one of the others.

**It is lifted** by the leader's next pull once `D` is a voter in the applied membership, is not being removed, and has
promised the shard's floor: the removal failed, the drain was cancelled, or `D` became a voter again. The floor may have
moved without `D` in the meantime. Each request carries the leader's term and a number that also grows over restarts of
the leader, which can lead again in the same term. A voter refuses one that is older than what it has seen.

**Why nothing is lost.** `D` can be counted together with any other voter, so all of them have to fence it. Let `s` be
acknowledged by a set `A` with `D`, at least `a` voters (R3-2). None of the other `a − 1` named `D`, so each stored `s`
before it noted the fence, and so before the round of step 3 began. That round has `T` complete voters among the `N − 1`
others, and `(a − 1) + T > N − 1`, so it finds `s`, also if `D` stored it later. An acknowledgement that does not count
`D` has all its copies on voters that stay.

**Limits.**
- If one of the others is not complete or does not answer, `D` is not removed, and the drain waits. Then a write
  acknowledged by `D` and that voter only could be lost. So **two dead voters of one shard block each other**, also with 5
  voters, where a quorum is still up. That can happen to the bootstrap shard, which every node votes in. What an operator
  may accept here is open (`specs/escalations/2026-12-24-a-dead-voter-cannot-be-removed.md`).
- While `D` is fenced and still a voter, the others need a majority without it. With `{D,2,3,4}` that is all three.
- A voter that loses the disk of its Raft log loses its fences too. It does not vote then (R3-3, last point).
- A fence can outlast its reason for a while: while the drain tries again and another voter is silent. While a member that
  answers is fenced, the leader moves the floor also on a shard without writes, so that the member can promise it.

**A sealed node still serves clients** (2027-01-01). Its own store takes no copy, so it asks the other voters, and the write
needs enough copies there. Until then every write that came in through a sealed node was refused, also when all others were up.

**A seal is lifted, too** (2027-01-01). The leader does it with its next pull, under the same conditions as for a fence:
`D` is a voter in the applied membership, is not being removed and has promised the floor. `D` must have answered that pull
itself, and it does not drain: the next attempt would seal it again. It works as follows:
1. The leader drops the view that `D` gave at the seal. It no longer stands for what `D` holds.
2. It asks `D` to lift the seal. `D` keeps the stamp of the last request (the leader's term and number, as for a fence)
   with the seal, on the same disk as its intents. It refuses a lift that is not later than its seal, and a seal that is older
   than its last lift.

**The view of a seal holds in one term only.** It is kept with the stamp of its request, and a round counts it only if it
began in that term: another leader may have lifted the seal since, and this one would not know. For the same reason a
barrier is refused, and a removal stops, if the term at its end is not the one it began in. An answer of `D` itself is newer than
that view; if it says that `D` is not sealed (another leader has lifted it, or `D` has another store), the view is dropped.

*Why nothing is lost.* Within a term only its leader lifts the seal, and it drops the view first. So a round of that leader
that counts the view began before the lift was sent. What `D` acknowledges afterwards was acknowledged after the round
began, and the round need not have it. A leader that has been replaced and does not know it can count a view whose seal the
next one has lifted. It can commit neither a floor nor a change of the members then. And none of its barriers ends: nobody confirms
`ReadIndex` to it while it does not lead, and if it leads again, the term is another one. The floor is safe because a seal never counts as a promise: `D` is bound by what it has promised, or it
is not among the `T` voters. While `D` is being removed the leader sends no lift, and one that is late has the older stamp.

*Limits.*
- A seal that a node has from an older version has no stamp, and nobody lifts it until `D` is sealed once more: drain the
  node again and cancel that. Until then it serves clients, and only its own copies are missing. An older version reads every
  seal file as a seal, also one that was lifted.
- **While the versions of a cluster are mixed, drain no node, or at least cancel no drain.** A leader that has not heard of the
  drain yet can lift a seal too. A leader of the older version keeps such a view for ever and
  counts a seal as a promise. If a newer leader lifts the seal and the older one leads again, a barrier can miss a write.
- The membership change is sent right after the last look at the term. A leader that loses the lead and wins it back
  between the two is not noticed.


### Costs and limits
- One synced promise per voter, round and shard, only when there is something to settle. Puts wait for that sync.
- `S` holds about 15–20 s of writes, some 400,000 sequences at 20,000 writes/s, a few MB. A voter that hangs stretches
  a round to the gather timeout.
- `S` grows while fewer than `T` complete voters answer, or while the voters' clocks are behind `F + lag`. With
  `N = 3, a = 2` this happens with one voter gone and another back from a power loss: both acknowledge writes, and the
  second cannot become complete without the first. With `a = 1`, or 5 voters and `a = 2`, one or two voters away are
  enough. At 500,000 entries the leader alarms. At 2,000,000 the ingress refuses new intents (503), which is 100 s at
  20,000 writes/s. It never forgets an entry. The way out is to bring back the missing voter. One that is dead can
  be drained while all others are up and complete (R3-9).
- With `N = 3, a = 2`, a voter that is gone and another back from a power loss also stop barriers and election recovery
  until the first is back: POSIX reads and reads with a token answer unavailable. After a leader change nothing is
  incorporated until then either.
- A voter whose clock is more than 20 s behind the others acknowledges nothing. With another one down, writes stop.
- A put on its way for longer than `lag` is refused.

### Rejected
- *A longer window:* any window is a guess.
- *One "highest incorporated sequence":* sequences reach the log out of order.
- *The leader in every acknowledgement:* exact and simple, but every write then waits for one node, which this ADR
  exists to avoid.
- *An id derived from the client's key and content* (first draft): it contradicts ADR-042 §8, needs a window of its
  own, and can answer with content that a newer write replaced.

### Not covered
- **A refused PUT whose intent survives** can still enter the log after a later acknowledged DELETE. The floor shortens
  the time in which it can.

### R3-10. A synchronous append that the server sends again (2026-12-25)
A flush, a rename and a removal over NFS are appended without an intent. If the answer is lost, the client asks again and
the server sends again. Both could enter the log. So such a change has a sequence too:
- It is minted directly before the change is first proposed, and kept with it. **Every** further send has the same one,
  also to another shard: a split's child and a merge's upper shard know the sequences of the log they come from.
- The leader proposes it as `Once`. `apply` refuses it by range and state, as any append, and then asks the settled set
  as for an intent (`Settled::enter`). It costs one commit, as before.
- The leader refuses a sequence that is more than 20 s ahead of its clock, and a new one while the settled set is full.
  One that the log knows already is answered.
- The answer is a position. The node waits until it has applied the log up to there, and takes the outcome that its
  hydrator has noted under the change's id. Outcomes of changes that nobody has an answer to are kept.
- If the floor has passed the sequence, the log cannot tell whether it has it, and says so. The outcome tells, or else
  the rows. If neither knows the change, it is not in the log, and it is sent under a new sequence.
- What a shard could not judge, because the key went to another one before it, is sent there under a new sequence. What the
  first shard said of it is forgotten then: it says nothing of the second send.

*Limits.* What a client sends as a new request is a new write: a CREATE, a MKDIR, a PUT, a delete by id. A single node
without Raft appends it plainly. That a rename or removal repeats one without an answer is known on the server that sent
it, in memory, for 60 s. After that it is a new request, and a rename is made twice if the file has its old name back. If
the server never heard what became of the first send and the file is as the client wants it, the answer is "done", although
another server can have made it so.

### R3-11. The chunks before the intent (2026-12-25)
`I-L5` lets nothing refer to a chunk that is not on `min_acks` nodes. Since `e1d9508` the gateway sent chunks and intent
at the same time and waited for both. The acknowledgement was right, but a leader puts every intent it finds in the
log, also that of a write that then lost its chunk quorum. The refused object appeared, and its content was on one node.
- A write sends its intent only once every chunk has its quorum. The sequence is taken after that, so a slow chunk write
  does not age it.
- A node keeps a chunk that no row names for a grace period only (`I-C2`). A write that took longer than the time after which
  it has to ask again asks before the log hears of it, and once more before the acknowledgement. If too few nodes keep a
  chunk although it was sent again, the write is refused and the log has nothing of it.
- **Cost:** the wait is the sum of both and no longer the longer of the two. Content that travels in the log entry has no
  chunk, and pays nothing. Measurement: `enforcement-parity.md`, "Chunks before the intent".
- *Rejected for now:* sending both at once and holding the intent back until the ingress confirms its chunks. It would give the
  time back, but an intent whose confirmation is lost must then be judged by asking the nodes for the chunks, and until
  they answer it stands in the way of every barrier of the shard. That is a design of its own.

### R3-12. A write with a condition (2026-12-26)
`If-None-Match: *` and `If-Match` were judged on the node that received the write, so writes on two nodes could both
succeed. Such a write now takes the way of an NFS create:
- Its Create carries the condition: the name is free (`Absent`), or leads to that object (`Is`). The hydrator judges it
  in the order of the log, on every node alike. If it does not hold, the Create does nothing.
- It is not acknowledged early. It meets the barrier of a synchronous named write, is appended without a sequence, and is
  answered with the outcome that the log gave it: success, 412, or 503 if the node cannot tell within 10 s.
- The node judges the condition itself too, after the barrier. That is only to store nothing for a write that is too late.
  It judges by what it has applied, and not by writes that are under way: those can still be refused.

*Limits.* A write that the log refused leaves its chunk references, as a refused flush does. A client that repeats a write
after an answer it did not get can be told 412 because of its own first try, as with any S3 service.

### R3-13. Forcing out a voter although another one is missing
**Design, revision 3, 2026-12-28; built.** Decided by the owner on 2026-12-26: it may lose acknowledged writes, and takes
two different cluster admins (`specs/escalations/2026-12-24-a-dead-voter-cannot-be-removed.md`). It is a step of a drain: only
a draining node can be forced out, so its replacements are placed and `I-N3`'s floor of voters holds as always. Gate 1
(adversary) rejected revision 1; what it found is marked *(G1-n)*, and what it found in revision 2 *(A)* to *(D)*.

**Names.** `D` is the voter to be removed. The other voters are *complete*, *unsure* (they answer and are not complete, R3-3) or
*silent*. `L` are those that answer, complete or not. `M` are the unsure and the silent ones.

**What can be lost.** A write that was acknowledged before the fences of step 3, and whose copies were on `D` and voters of `M` only.

**An ingress node with an old membership** *(G1-1)*. `D` and a silent voter can be alive, cut off, and take writes by a
membership in which the two are a majority, for as long as the cut lasts. Fences do not help: no voter of `L` is asked. So
every answer to a put also names the newest change of voters that the answering voter has in its Raft log, committed or not, read
after the put is stored: its whole log id, term and index. An ingress node does not count an answer that names a newer one than the
last entry it had applied when it began the count.
- *Where it comes from (A).* The log store notes it when it takes the entry, before openraft hears that the entry is stored, and takes it
  back when the log is truncated (`VoterChanges`). At a start it is read from the log, and from the snapshot before
  that. A snapshot's membership is committed, so it is kept apart and stays when the log is cut: otherwise a voter that takes back an uncommitted change after a restart
  would name none at all. Raft's metrics will not do: a voter can have helped to commit a change that they do not show yet.
- *Why the last applied entry (slice 1).* Revision 3 compared with the entry of the ingress node's membership. A change that a later leader took back would then
  be newer for ever at a voter that still has it. By the whole log id this cannot go wrong: if a change is committed and not newer than
  an applied entry, the ingress node has applied it too.
- *Why it is enough.* Leaving a membership takes a majority of it, or, out of a joint one, a majority of the new half; as one voter
  changes at a time, that also meets every quorum of the old one. So a counted voter knew of the successor, or had stored the write before
  that existed. An entry that is truncated later only causes refusals.
- *What it costs.* A change of voters passes through every shard with a write in flight now and then. The ingress node waits until it has
  applied what was named, for at most 3 s, and counts again under the same sequence. From then on it never says that the shard kept nothing of the write
  (`KeyOutOfRange`): voters may have it, and the gateway would write it a second time elsewhere. An entry that changes no voter, as for a new learner, is not
  named. If a change cannot be committed, because a voter dies in the middle, writes on the shard stop until it is; before, they were acknowledged and did not
  reach the log.

This is for every write, forced removal or not, and closes the same hole for a voter that comes back after a removal.

**On the shard,** its leader, in order:
1. *Without loss, if that can be.* R3-9 comes first, each time.
2. *Only what was shown.* The request names for each shard its other voters that were unsure, and those that were silent. Each
   voter that is not complete now must be named, and one that was shown as unsure must answer *(G1-6)*: it may have the only
   copy, and the admins were not told that its answer would be missing. `L` with the leader must be a majority of the voters. Else nothing
   happens.
3. *Fences.* The removal goes to the audit log *(G1-8: writes can be lost before the membership changes)*. All of
   `L` fence `D` (R3-9), and all must.
4. *Waiting.* The floor will have to pass `W` = max(the clocks of `L`, the highest `F + lag` they have applied, both as they were at the fences) + 20 s
   *(G1-7: so far ahead of its clock may a voter accept a sequence, R3-3)* + 5 s (the skew assumed between clocks, `A-NG18`). Until a majority of the
   clocks is `lag` past `W`, rounds go on in which **`D` and the silent voters are excused**: a round counts if all voters that are not excused have
   answered. They ask for the usual promise (clocks − `lag`), never for `W` itself: that would refuse everybody's new writes. They
   bring everything into the log that `L` holds, and **propose no floor** *(C)*; one that has the ordinary number of complete voters may, as always. Up to here nothing is lost. A removal that is given up leaves
   `D` fenced until a round lifts that, and sealed if it has answered: then it leaves without a loss once the others allow it.
5. *The floor.* `D` is asked once more to seal itself. If it answers, this ends, and the removal without loss goes on. The request is
   confirmed once more with the control plane. The voters that have answered since the fences lack no more than was shown, or this ends: one that was
   complete at step 2 can have lost its intents since. What they hold is stored at the leader as soon as it is seen, not only at the end. Then one floor is proposed, at or above `W`, from a last excused round. From here on what only `D` or `M` had
   never enters the log.
6. *The membership* changes, if it is still the one that was asked. The floor and this are tried for 30 s together, as long as the same nodes vote. If that fails, writes may be lost and `D` may be a voter still;
   the answer says so (`HalfDone`), and it is not the answer of a removal that lost nothing.

**How long.** 35 s, and the spread between the clocks of `L`, up to 10 s for the last round if a voter is silent, and more if somebody waits for a barrier meanwhile: such a round
waits for the silent ones as always. After 120 s in all it is given up. If that spread is more than 20 s the removal is refused and names the
node whose clock is off. New writes go on meanwhile if they went on before. Reads, barriers and deletes that were refused before stay refused until the end.

**The excuse belongs to the removal.** It holds from step 3 until the removal has ended, one way or the other, on this leader. It
covers the recovery round that a new leader needs before it may do anything *(G1-2)*: with `{1 dead, 2, 3 unsure, 4}` that round
never has its three complete voters, so without the excuse nothing would begin. A removal asks for rounds by itself, so an idle shard
runs them too. **An excused round is kept apart** *(B)*: no barrier from outside may pass on it, it makes no loss good, it does not count for the cut of a
split, and a term that was recovered by one counts as not recovered as soon as the removal ends. A new leader begins at step 1, by the request in the control plane.

**Why the floor has to move first.** A voter of `M` can come back. If it still had a write that the shard has given up, a later round
would put it into the log. A newer PUT of the name would win over it, but a DELETE, a flush, a rename or a conditional create would be undone:
those leave no time behind to compare with. A lost write must stay lost.

**Why no more is lost.** Let `s` be acknowledged with a **complete** voter `v` of `L` among its copies. `v` stored it before it promised (R3-2), so its
answer held `s`, or `s` is in the log. An unsure voter's answer has what it still has. After the fences no acknowledgement counts `D`
if a voter of `L` is in it. `L` is a majority, so by the current membership one always is, and by an older one the rule above ends it.

**After it** *(G1-10)*:

| Voters | After 1 is forced out |
|---|---|
| `{1 dead, 2, 3 unsure, 4}`, `a = 2` | takes writes and answers barriers. All three answer, so 3 becomes complete |
| five, two dead | takes writes; the second goes by R3-9 |
| five, two dead, one unsure | takes writes; barriers and recovery wait until the second is forced out too, by a request of its own |
| `{1 dead, 2, 3 silent, 4}` | refused: no majority. Raft itself cannot change such a group, and this is no way around that |

**On the control plane:**
- Both calls, *propose* and *answer*, are taken **at the leader of the control plane only, from the caller's own certificate** *(G1-4)*: a
  cluster admin's (`OU=admin` and a name, `roles::admin_person`, as for `I-K22`). Neither is a command that another node may forward
  (`forwardable`), so no node can speak for a person. Another node answers who leads. Without TLS: refused.
- `ProposeForcedRemoval { node, reason, admin, at, shards }`. The state machine gives it its number when it applies it *(D: a proposer
  who chose the number could let a request end and use it again for a larger loss)*. The leader asks every node, and the leader of each shard that lists `D`
  answers which of its other voters are unsure and which are silent. Shards that need no force are left out. A node that takes more than 3 s to answer is asked by each leader once, not for
  every shard. A shard without a leader, or whose leader does not answer, is listed as one that
  **cannot be helped** *(G1-3)*, shown, and left alone; it does not stop the others. Refused: a node that does not drain, and a request
  that would help no shard.
- `AnswerForcedRemoval { id, admin, approve, at }`. The state machine refuses the proposer's own name, and compares there, when the
  entry is applied. The state of the shards is asked for once more before it: if one lacks more than was shown, the answer is refused and somebody proposes anew.
- One request for a node, open or approved. An open one ends after an hour, an approved one an hour after its approval. The leader stamps `at` with
  its own clock. Whether one still holds is asked of the control plane as confirmed now, by its leader's clock: before step 3 and again
  in step 5.
- Cancelling the drain ends the request. It does not bring back what the floor has already ruled out, and says so.
- While a request is open or approved, the drain is not given up for taking too long (`KISEKI_DRAIN_TIMEOUT_SECS`) *(G1-9)*, and
  has that time anew afterwards.

**In the drain driver** *(G1-5)*: a shard with an approved request tries that removal before any other step. Whoever's removal failed last is tried
last. Forced removals of several shards run beside each other, at most 16 on a node, because each takes most of a
minute.

**Audited before the effect** (`I-A7`): the proposal; the approval or refusal; for each shard the removal, before step 3, with both
admins, the reason, and the voters that were unsure or silent; afterwards its result, also if it went without a loss. That is in the cluster's own trail, which its admins read. The trail of the shard's tenant says the same
without the admins and the reason, which may be about others. The admin web port says that a node has a request and whether it is approved, and takes none: it
knows one shared token and no persons.

**Limits.**
- A drain needs other nodes that do not drain, as many as a chunk has copies (`I-N4`): 3 with 3 to 5 nodes, 6 from 6 nodes on. In a cluster of
  exactly 3 or 6 a node has to be added first, which a production cluster cannot do yet.
- The control plane's own group keeps the seat of a dead node
  (`specs/escalations/2026-12-28-an-evicted-node-keeps-its-seat-in-the-control-plane.md`).
- Clocks are trusted as everywhere in this section: a sequence that is only on `D` and a silent voter was admitted by their clocks.
- When a voter of `M` comes back, the alarm for intents that the floor passed unseen goes off for what was lost. That is what it is for.

**Slices.** (1) What a put's answer names, for every write. *Built 2026-12-28.* (2) The removal on the shard. *Built 2026-12-28.* (3) The request, the two calls, the driver, the audit, the command line. *Built 2026-12-28.*
Tests that come first: an ingress node with an old membership, cut off together with a silent voter; a barrier that waits during an
excused recovery; `D` coming back during the wait; a DELETE that a returning voter must not undo.

### Slices
0: a sequence is used once. A: `F`, `S`, promise, round, prune, ingress rules. B: multipart
completion and abort. C: order check, kernel, Lean unit, bridge. D (with `I-L17`): split. E: R3-10.

**Reviews:** gate 1 twice (2026-12-24). The first broke the draft in five ways, among them an identity derived from the
client's key and an acknowledgement counted from a voter after a power loss. The second found the overlap argument
sound and asked for R3-0, the terms of "complete" and the two clock bounds. A third reading asked for the removal of
the clean-stop mark, complete voters in barriers, a replicated `min_acks`, and the format change. A fourth found that a
new shard could have blocked itself. Its proposal was that all `N` voters answer first, so a node that is down when a
namespace is created would hide the namespace's writes; the state of the Raft log tells a new store from a wiped one
instead.

## Amendment (2027-01-02): a writer without the shard, and who gives up references

**Status of amendment**: decided 2027-01-02, **not built** (Phase 32, steps 4, 10, 12, 13 and 18 of `specs/implementation/phase-32-order.md`). Until then: every node has every shard, so the node that takes a write keeps the first copy of the intent itself. The node that sent a removal gives up its references,
and only its memory keeps that from happening twice (`specs/escalations/2026-12-22-late-and-stale-intents-vs-deletes-and-failed-writes.md` §9).

- **The intent** (§2). A node without the shard hands it to a member, the leader first. That one's copy counts as the ingress node's own, and its rule about an old membership (R3-13) runs there.
- **The clock** (R3-4). A node learns the floors only of the shards that it has. So every answer of a member has its floor plus the lag, and the asker raises its own clock to it. A write looks before it gets its sequence. Whoever asks
  whether a chunk is used names a moment, and the member takes the later one of that and its own.
- **Confirmations.** `KISEKI_MIN_ACKS` counts up to three, as a shard has three members (ADR-026).
- **References are given up by the shard whose log removed the object** (`I-C2`), and not by the node that was asked. The entry that removes an object leaves a note of what it named, in the same batch on each member. The leader of that
  shard sends these to the log that counts, in the order of their places. That log remembers for each such pair of shards how far it has come, and takes what is next and nothing else. So one position tells all repeats, however late, and it is kept for good, also when the
  shard is closed. Who sent the removal may die, ask again or never hear the answer: nothing leaks and nothing is given up twice.
- **The settled floor is not used for this.** A reference can be given up long after its removal, when the floor has passed it, and would be refused.
- **The bootstrap shard** has three voters like the others, so R3-9's limit about it goes.
