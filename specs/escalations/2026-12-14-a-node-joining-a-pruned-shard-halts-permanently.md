# A node joining a shard whose deltas have been pruned halts permanently — the composition store is the post-prune record, and there is no way to obtain one

**Date:** 2026-12-14
**HEAD:** `5ee3a0b3` (`docs/write-envelope-and-fs-escalation`)
**Asked of:** architect — arising from "can the snapshot carry the
materialised composition index instead of a parallel fjall store, so
there is one mechanism fewer?"
**Stance:** adversary. Every code claim is cited by file and line. The
answer to the question asked is **no, for a reason I had wrong** (§2);
the investigation found an unrelated defect on the way (§3), which is
the reason this file exists.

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

**The obstacle I expected is not real.** I had assumed followers replay
deltas for other consumers (the view stream processor, watermarks), so
the snapshot would have to carry both. Measured against the tree:

- `read_deltas` has **exactly one** production caller —
  `crates/kiseki-composition/src/hydrator.rs:346`. Every other call site
  is under `tests/`.
- The `LogOps` `register_consumer` / `advance_watermark` have **zero**
  production callers. The `sp-nfs`, `sp-fast` and `audit` consumers
  exist only as test fixtures (`tests/steps/log.rs:781`, `:854`,
  `kiseki-log/src/store.rs:1005`).
- Shard split does not read below the boundary — it *refuses*
  (`kiseki-server/src/storage_admin.rs:3733`,
  `split_shard_pruned_boundary_refuses_failed_precondition`).

So the snapshot's `deltas` field serves exactly one consumer, and the
swap would be a swap, not an addition.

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

## 4. Asks

1. **Is a node joining a pruned shard a supported operation?** If yes,
   §3 is a P1 correctness gap and needs a seeding path (snapshot-side
   index transfer for the *joining* case only, or a peer-to-peer
   composition-store copy, or a documented operator procedure). If no,
   say so in ADR-040 and in `docs/operations/`, because nothing
   currently says it.
2. **Should the halt latch be clearable?** "Latches; operator clears"
   describes intent, but no mechanism exists to clear it — not a CLI
   verb, not an admin RPC. Either build one or stop claiming it.
3. **Does I-CP5b's 503-on-lookup-miss cover a permanently halted
   shard?** It is written for a transient gap. A latch with no release
   is not transient.
4. Record §2's finding — that the hydrator is the *only* production
   delta consumer — somewhere durable. It is load-bearing for any
   future change to snapshot contents, and it is currently discoverable
   only by grepping for test-only call sites.
