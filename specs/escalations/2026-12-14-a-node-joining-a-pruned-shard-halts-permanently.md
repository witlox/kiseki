# A node joining a shard whose deltas have been pruned halts permanently — the composition store is the post-prune record, and there is no way to obtain one

**Status** (2027-01-02): **closed.** Scenario "A node that lost its composition store
after pruning rebuilds it from the shard base". A drain adds members in production now.

**Earlier status** (2026-12-18): **resolved in code for the reachable case.**
ADR-040 §D6.2 is built (rev 6; Phase 28b). A node that lost its
composition store after pruning pulls the shard base from another voter
and resumes. This is witnessed by the scenario "A node that lost its
composition store after pruning rebuilds it from the shard base" in
`multi-node-raft.feature`, tagged `@lemma:I-L4`. A node *joining* a
pruned shard is still refused at membership (`guard_replica_add`), and no
production path adds one.

Earlier status, 2026-12-15: **open** — §5 records the spec-level resolution (`theorem.md` §7 G1, G2); the construction is now decided (ADR-040 rev 3 §D6.2, Phase 23e, `theorem.md` G39e), and nothing is owed on the spec side. It is unbuilt, and shipped pruning violates `I-L4` as amended. What remains is implementer work. Clauses: (T), (D), (R).

**Date:** 2026-12-14
**HEAD:** `5ee3a0b3` (`docs/write-envelope-and-fs-escalation`)
**Asked of:** architect — arising from "can the snapshot carry the
materialised composition index instead of a parallel fjall store, so
there is one mechanism fewer?"
**Stance:** adversary. Every code claim is cited by file and line. The
answer to the question asked is **no** (§2); the investigation found an
unrelated defect on the way (§3), which is the reason this file exists.

**§2 carries a correction block that retracts two claims from this
file's first revision** — "`read_deltas` has exactly one production
caller" and "`register_consumer`/`advance_watermark` have zero". Both
were false, both were mine, and the corrected count turns up a second
defect (§2, "A second gap"). Read that block before reusing any call-site
count from here. §1 and §3 never depended on those numbers and are
unchanged.

## Cross-references

- `specs/architecture/adr/040-persistent-metadata-stores.md` — the ADR
  that establishes `CompositionStore` as a durable store. §D7 rejects
  leader write-through.
- `specs/invariants.md` I-CP5 / I-CP5b — the compaction-gap halt.
- `specs/implementation/enforcement-parity.md` — the programme this sits
  under (Specified ≠ Proven ≠ Enforced).
- Commits `6e4d0e6e` (made the index non-durable) and `5ee3a0b3`
  (reverted it, with the constraint test-pinned). The revert's reasoning
  is §1 here.

---

## 1. Settled: the composition index cannot be made non-durable

`prune_deltas_below_gc_boundary`
(`crates/kiseki-log/src/raft/state_machine.rs:799`) ends in
`self.deltas.drain(..cut)` (`:838`). `snapshot_bytes` (`:854`)
serialises that **same `Vec`**. So a pruned delta is gone from the
snapshot too — there is no second copy anywhere in `kiseki-log`.

A composition index held only in memory therefore cannot be rebuilt
below the prune boundary. Pinned by
`kiseki_composition::hydrator::tests::boot_rebuild_cannot_restore_a_pruned_shard_and_says_so`.

**The store's durability is what licenses pruning.** It is not a
redundant copy of the log; it is the materialised state that outlives
the log's bounded window.

## 2. The question asked: move the record into the snapshot — no

The hypothesis was that if the snapshot carried the materialised index
rather than raw deltas, the separate store would be redundant and
pruning would stay safe by construction.

> **Correction (same day, after review).** The first revision of this
> section claimed the obstacle was not real, on the strength of
> "`read_deltas` has exactly one production caller" and "the `LogOps`
> `register_consumer`/`advance_watermark` have zero". **Both claims
> were false.** They came from a `grep -v "mod tests"` filter that
> excludes `tests/` directories but *not* `#[cfg(test)]` modules inside
> `src/` files — so test call sites in `store.rs`, `persistent_store.rs`
> and `raft_store.rs` were miscounted as absent while production ones
> were missed. The corrected method compares each call site's line
> number against its own file's test-module start. The §2 **verdict**
> below is unaffected — it never depended on those counts — but the
> evidence paragraph did, and this is what it should have said.

**The obstacle I expected is real.** Production `read_deltas` callers,
excluding forwarding wrappers (`instrumented.rs`, `persistent_store.rs`,
`grpc.rs`):

- `kiseki-composition/src/hydrator.rs:346` — the composition hydrator.
- **`kiseki-view/src/stream_processor.rs:153` — the view stream
  processor**, the very consumer I claimed did not exist. It is live:
  `runtime.rs:3037` spawns it on a 100 ms loop.
- `kiseki-log/src/auto_split.rs:153` and `merge.rs:185`, `:196` —
  split/merge redistribution. (Split *also* has a pruned-boundary
  refusal, `storage_admin.rs:3733`; "it refuses instead of reading" was
  the wrong way to put it — it does both.)
- `kiseki-log/src/raft_shard_store.rs:2046`, `:2365`.

And `register_consumer`/`advance_watermark` have **ten** production call
sites, including `raft_shard_store.rs:1537` (the hydrator watermark
round) and `web/api.rs:1038`.

So the snapshot's `deltas` field does **not** serve one consumer, and
the swap would have been an addition, not a swap.

### A second gap, found by the correction

The view stream processor reads deltas in production but **does not
register a log consumer watermark**. Its `advance_watermark`
(`stream_processor.rs:185`) is the *`ViewStore`'s* — `(view_id,
position, now_ms)` — not the log's `ConsumerWatermarks`
`(shard_id, consumer, position)`. Nothing in `runtime.rs:3025-3052`
registers one on its behalf.

`gc_boundary()` is the min across *log* consumers
(`watermark.rs:54-56`), so **it does not account for the view stream
processor at all**, and pruning can outrun it.

It also has no gap detection. The hydrator halts when
`deltas.first().sequence > from` (`hydrator.rs:368`); the stream
processor's loop (`:153-160`) checks only `is_empty()`, so a pruned
prefix is **silently skipped** and the watermark advances past it — no
halt, no warning, strictly weaker than the hydrator.

Impact today is limited, not absent: the production wiring builds the
processor via `TrackedStreamProcessor::new`, which binds `NoopHandler`
(`stream_processor.rs:89`), so the deltas are read and dropped. The
defect is latent until a real `DeltaHandler` is wired — at which point a
view can silently miss a pruned range.

**The actual blocker is bounded vs unbounded.** The delta window is
bounded by the prune boundary. The materialised index is O(objects in
the shard's namespaces). And snapshots are whole-blob, in memory, on
both sides:

- `snapshot_bytes(&self) -> io::Result<Vec<u8>>` (`:854`)
- `install_snapshot` → `postcard::from_bytes(&data)` (`:1261`)
- no chunking, streaming or partial-snapshot path anywhere in
  `state_machine.rs`

Moving the index into the snapshot converts a bounded transfer into one
that scales with object count, per shard, resident on leader and
follower. That is the structural reason the two are separate, and it
**reinforces** §1 rather than overturning it: the log is a bounded
recent window, the composition store is the unbounded materialised set.
They answer different questions.

**Recommendation: close this line.** Six-to-three is not available by
merging these two.

## 3. The defect: a joining node halts, permanently, and nothing clears it

Found while establishing §2. This is independent of §1 and §2 and is
the part that needs a decision.

The composition store is the post-prune record **for a node that was
present while those deltas were live**. A node that was not present
cannot obtain one. The chain:

1. A fresh node's composition store is empty, so its hydrator seeds
   `last_applied_cache` from
   `last_applied_seq(shard_id).unwrap_or(SequenceNumber(0))`
   (`hydrator.rs:246-254`) — it starts at 0.
2. It polls from seq 1. The first visible delta is at the prune
   boundary.
3. `first.header.sequence.0 > from.0` → `enter_halt_mode`
   (`hydrator.rs:368`).
4. **Nothing clears a halt.** There is no `clear_halt`, `unhalt` or
   halt-reset anywhere in the workspace. The metric help text states
   the intent: *"Latches; operator clears."*
   (`kiseki-composition/src/metrics.rs:150`). The flag is durable
   (`persistent/fjall.rs:628`, `:758`).
5. `install_snapshot` restores `inner.watermarks` from the snapshot
   (`state_machine.rs:1315-1319`) but populates **no** composition
   state. The follower inherits the boundary without the materialised
   state beneath it.

There is no seeding path. `kiseki-chunk-cluster/src/scrub.rs` contains
**zero** occurrences of "composition" — the under-replication scrub
covers chunks, not compositions. (`runtime.rs`'s remark that "Raft
re-replicates lost compositions via the under-replication scrub on
restart" should be read as covering chunk data; it does not describe a
composition-index recovery path, and I over-read it in `6e4d0e6e`'s
commit message.)

### Blast radius is bounded, by accident

A halted node's reported position freezes. `gc_boundary()` is the min
across consumers (`kiseki-log/src/watermark.rs:54-56`), and
`advance_hydrator_watermark_round` skips the round entirely unless
**every** voter reports (`raft_shard_store.rs:1505-1525`), warning
*"delta pruning (I-L4) is stalled until every voter reports"*. So the
first halt pins the boundary and stops further pruning cluster-wide.

That caps the damage but is not a fix: the halted node still serves 503
on lookup-miss for that shard until an operator intervenes, and the
cluster stops reclaiming log space meanwhile.

### What I did not run

I did not stand up a multi-node cluster, prune a shard, and then join a
new node. The chain above is read from code, and every link is cited,
but the end-to-end reachability is **inferred, not observed**. The
reachability linchpin is that a joining node registers hydrators for
every shard the control-plane state machine knows about — which is
`hydrator_registry.rs`'s own documented behaviour, not something I
exercised. Treat §3 as a strong code-level argument awaiting a test,
and write that test before acting on it.

## 3a. Note for the architect — ask 1 investigated; it is one question, not a guard

Asked 2026-12-14 after §3 was written. **Ask 1 as originally phrased is
wrong twice over.** Read this before answering any of §4.

**It is already documented.** `kiseki-control/src/node_lifecycle.rs:477-485`
describes this exact scenario almost verbatim — *"a fresh replica cannot
replay pruned history to rebuild its composition and its hydrator would
halt permanently (ADR-040 §D6.3) … the lift is composition bootstrap under
delta GC"*. So §4's "nothing currently says it" is false. What is missing
is enforcement, not description.

**And the documented guard does not exist.** The comment says the
consensus-layer adapter refuses the replica add with `DeltaLogPruned`.
But `RaftMembershipAdapter` has **no production implementation** — the only
two are `CapturingAdapter` (`node_lifecycle.rs:654`, past that file's
test-module start at 547) and `RecordingMembershipAdapter` (under
`tests/`). `execute_drain`, which drives the replacement, has **no
production caller**. And `drive_voter_replacements` loops
`for shard_idx in 0..shard_count` calling `adapter.add_learner(replacement)`
with **no shard id** — the adapter is never told which shard, so it could
not refuse per-shard even in principle. Specified and documented; never
built.

### Two starving blocks

1. **Log reclamation starves, silently.** A halted hydrator's `poll`
   returns 0, but the background loop reports `last_applied()` after
   *every* poll (`hydrator_registry.rs:166`, deliberately — "not just
   applying ones"). The position freezes, so `gc_boundary` — the min
   across consumers — pins forever. Both reclaim paths clamp to it:
   `prune_deltas_below_gc_boundary` and `truncate_log`'s
   `retain(|d| d.sequence >= gc_boundary)` (`openraft_store.rs:1270`).
   **No path reclaims the log, including the operator-facing one.** The
   delta log then grows until the disk fills.
   It is silent because the "delta pruning (I-L4) is stalled until every
   voter reports" WARN (`raft_shard_store.rs:1516`) fires only for a
   *missing* voter. A halted voter reports normally; the round runs and
   the `min` simply never moves. The sole signal is the latched halt
   gauge — the one with no clear mechanism (ask 2).
2. **Read starvation is node-wide, not shard-scoped.** `halted_any()` is
   `self.halted.lock().values().any(...)`, so one halted shard makes that
   node answer 503 on *any* lookup-miss (`mem_gateway.rs:1764`).
   `CompositionId` is a UUIDv4 with no shard routing, so the narrower
   question cannot be asked without a data-model change — the code says
   so itself.

### The ratchet: redundancy decays and cannot be restored

Below the GC boundary the name→chunk mapping exists **only** as N
node-local fjall composition stores. The log no longer has it; snapshots
no longer have it (same `Vec`). Those N copies are not replicated — they
are independently *derived* from the same log, which works only while the
log still holds the range.

Nothing transfers a composition store between nodes: the only cross-node
composition code is `slab_compactor` reading its own local store, and
`kiseki-chunk-cluster/src/scrub.rs` contains **zero** occurrences of
"composition".

So with 3 voters: lose one → 2 copies, and the cluster can never return to
3, because the replacement's hydrator halts. **Redundancy decays
monotonically and is unrestorable.** R-3 / EC-4+2 protect chunks; Raft
protects the log *above* the boundary; nothing protects the composition
index below it. When the last copy goes, every chunk is still present and
nothing maps names to them.

### The circularity — this is the actual question

> The composition store is durable **so that the log can prune** (§1).
> But once pruned, that store becomes the only record of the pruned range,
> and it is node-local and un-re-derivable. So pruning trades bounded log
> growth for a record that is unreplicated by construction — and the halt
> that correctly refuses to read across a gap is also what freezes
> reclamation.

Both horns are bad: prune and take the ratchet; do not prune and the log
grows unbounded. **Ask 1 is therefore not "build the refusal guard."** That
guard converts "silently create a permanently-halted replica" into "cleanly
refuse to create one" — more honest, but it *guarantees* redundancy can
never be restored, and it would let the ask be closed while the failure
mode is untouched. Recommend building it only as a companion to, never
instead of, the composition-bootstrap path the code comment already names
as the lift.

## 3b. Note for the architect — ask 2: the latch conflates two populations

**Cause is singular.** The latch is set from exactly two call sites, both
compaction-gap evidence: `hydrator.rs:370` (first delta's sequence > `from`)
and `:379` (empty response + `earliest_visible_seq > from`). Nothing else
trips it.

**No clear mechanism exists at any layer** — this is not a missing CLI verb.
The `CompositionStorage` trait exposes only `halted(shard_id)` and
`halted_any()`, both readers; there is no setter. The flag is written solely
inside `apply_hydration_batch` (`fjall.rs:758`) and lives in the fjall meta
partition (`:628`). The admin surface only *reports* it, as
`composition_hydrator_halted` (`web/api.rs:690-705`). The only way to clear
it today is deleting the store on disk.

**One cause, two populations by recoverability:**

1. **Recoverable** — the log still holds the range (transient fall-behind,
   snapshot-install race; the shapes issue #87 tightened the predicate
   against). Wiping this node's composition store and restarting re-derives
   from seq 1 and succeeds: an empty store starts at `last_applied = 0`.
2. **Unrecoverable** — the range is pruned. Wipe, restart, re-derive from 1,
   meet the same gap, halt again. No operator action fixes it; this is
   §3a's ratchet.

The latch, the metric text and the absent verb treat these identically.
That conflation is the defect, more than the missing mechanism.

**Recommendation — do not add a bare "clear the halt" verb.** The latch is
what converts "my index is incomplete" into a loud 503 (I-CP5b). Clearing
the flag without making the index complete makes the node answer **404 for
compositions that exist** — a silent wrong answer replacing a loud
unavailable, which is strictly worse than today.

The safe operation is not "clear the latch" but **"re-bootstrap this
shard's index"**, with clearing as a *consequence* of a verified
re-derivation. Population 1 is buildable now (wipe + rehydrate already
works). Population 2 is blocked on ask 1.

**Minimum honest action either way:** `metrics.rs:150` reads *"Latches;
operator clears."* That documents a capability that does not exist, on a
gauge an operator reads during an incident. Build the population-1 path or
correct the text; what must not happen is leaving it advertising an escape
hatch that is not there.

## 4. Asks

1. **Superseded by §3a — read that first.** The question is not whether
   joining a pruned shard is supported (the code already says it is not,
   at `node_lifecycle.rs:477-485`) nor whether anything documents it (it
   does). It is: **pruning is currently unsafe for compositions — which
   invariant gives?** Either (i) build composition bootstrap under delta
   GC so a joining node can obtain the post-prune record, or (ii) stop
   pruning while compositions are node-local and un-re-derivable, and
   accept unbounded delta-log growth with an explicit operational bound,
   or (iii) make the composition record replicated rather than derived.
   §3a sets out the circularity, the two starving blocks and the
   redundancy ratchet that make this a single architectural choice
   rather than a missing guard.
2. **See §3b.** Not "should the latch be clearable" — there is no setter
   at any layer, and a bare clear verb would turn a loud 503 into a
   silent 404. The question is whether to build **re-bootstrap** (clear
   as a consequence of verified re-derivation) for the recoverable
   population now, and whether to correct `metrics.rs:150`'s "operator
   clears" immediately regardless, since it advertises an escape hatch
   that does not exist.
3. **Does I-CP5b's 503-on-lookup-miss cover a permanently halted
   shard?** It is written for a transient gap. A latch with no release
   is not transient.
4. **Should the view stream processor hold the GC boundary?** It reads
   deltas in production but registers no log consumer watermark, so
   `gc_boundary()` ignores it and pruning can outrun it. Either register
   it as a consumer (then the convoy covers it, at the cost of one more
   voice that can stall pruning) or state explicitly that views are
   best-effort and may miss a pruned prefix.
5. **Should the stream processor detect compaction gaps?** The hydrator
   halts on `deltas.first().sequence > from`; the stream processor
   checks only `is_empty()` and silently advances past a pruned range.
   `NoopHandler` masks this today — it becomes real the moment a
   `DeltaHandler` is wired.
6. Record the production delta-consumer set somewhere durable. It is
   load-bearing for any change to snapshot contents, and establishing
   it took a corrected grep method (see §2's correction note) — the
   naive one gets it wrong in both directions.

## 5. Spec-level resolution (2026-12-15) — escalation stays open

Stating the system's theorem (`specs/theorem.md`) settled the
*specification* side of §4; the *construction* is still unbuilt, so this
file remains open.

- **The circularity was a spec contradiction before it was a code
  defect.** `I-L4` permitted pruning while `I-X3` and `I-V1` required
  reconstruction from deltas alone — all three Confirmed. `theorem.md`
  §7 G1 resolves it: a shard's truth is the pair (shard base, retained
  suffix), and `I-X3` / `I-V1` are amended accordingly.
- **Ask 1 — which invariant gives:** neither truth nor durability.
  `I-L4` narrows: the GC boundary may advance only when the shard base is
  quorum-durable **and obtainable by any replica that joins**; until a
  construction provides that, the boundary does not advance
  (`theorem.md` §7 G2). This is option (ii) as the interim and (i)/(iii)
  as the destination. The construction is **ADR-040 §D6.2**, the earlier
  ADR: its §D6.1 made rebuild-from-deltas correct only *"as long as the
  snapshot exposes the full delta history"*, and pruning shipped without
  §D6.2. §2's "no" stands for its own question — replacing the
  snapshot's deltas with the index — and does not apply to §D6.2, which
  *adds* the base alongside them and allows a side-channel transfer for
  size.
- **Asks 2 and 3 — the latch:** with the precondition in force there is
  no unrecoverable population (`theorem.md` C5); the halt means
  "re-bootstrap in progress". A bare clear that converts 503 into 404 is
  forbidden by clause (R). `I-CP5` now says so.
- **Asks 4 and 5 — the view stream processor:** no spec change was
  needed. `I-L4` already requires *all* consumers, views included, to
  hold the boundary, and `theorem.md` C4 forbids any consumer advancing
  past a gap. Both are enforcement gaps against an unchanged spec.
- **Ask 6** is record-keeping and stands.

**Consequence for the running system, stated plainly:** shipped pruning
now violates `I-L4` as amended. Whether to stop pruning until §D6.2 is
built is an enforcement decision for the architect; the spec no longer
permits it.
