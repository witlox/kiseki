# Late, stale and failed intents: nine ways a write can come out wrong

**Status** (2026-12-26): **closed**; opened 2026-12-22. All five predate the leader's intent
pull (I-L2). The adversary reviews of the pull found them. Each was
confirmed by reading the code. Architect defaults are given per item, and
the owner may reverse them.

**2026-12-23:** item 1 was reproduced (37 of 40 deletes undone on a healthy
three-node cluster) and its default is built, on the I-V5 branch. Item 6 was
added. Items 2 to 6 are open and not built. The second review of #535 added items
7 to 9 (all older than that PR), and that PR closes item 5.

**2026-12-24:** items 2 and 4 are closed by ADR-047 Rev-3 (R3-1 to R3-5): the log knows for good which sequences it has,
nothing is dropped for its age, and no old intent blocks a barrier. Items 7 and 8 are closed by R3-6: the upload keeps what
it sent, and a completion or an abort settles that first. Items 3, 6 and 9 are open.

**2026-12-25:** item 3 is closed by ADR-047 R3-11: the intent goes out once the chunks have their quorum. Shown on
three servers: with the old order another node answered 200 for a PUT that had been refused. Items 6 and 9 are open.

**2026-12-25, later:** item 9 is closed, and was before anybody looked: since deletes are judged by their own log entry
(the D2 step of 2026-12-24), the hydrator says what that entry removed (`Removed`, `an_entry_says_which_references_went`),
and a second delete removes nothing. Item 6 is open.

**2026-12-26:** item 6 is closed, and with it all nine. A flush and an OPEN over NFS or a mount met the barrier already
(`NfsContext::send`, `open_or_create`). What was left is a write that goes into the log under a name in one request, the
native verb `put_object_posix`. It meets the barrier now. Shown in
`decoupled_ack.rs::a_synchronous_write_of_a_name_waits_for_the_writes_before_it`.

## 1. A delete can be undone by an earlier write that lands after it

- A `Delete` delta is written synchronously and carries no perspective seq.
  The hydrator unbinds the name unconditionally and clears its seq stamp
  (`crates/kiseki-composition/src/hydrator.rs::stage_delete`).
- **Sequence:** a PUT is acknowledged but not yet in the log. A DELETE,
  served from the ingress node's overlay, commits first. The PUT's delta
  lands next, finds no seq stamp, and binds the name again. The deleted
  object is back on every node.
- **Window:** about one committer tick when the leader holds the intent.
  When the leader missed it, the window is the pull interval (5 s default);
  before the pull it lasted until an election or a POSIX read.
- **Default:** `delete` meets the leader's read barrier
  (`await_posix_read_floor`) before it emits its delta. The barrier drains
  every write acknowledged before it, so the delete lands after them. Cost:
  one barrier per delete, and a delete then fails wherever item 4 blocks the
  barrier. The alternative, a seq tombstone per deleted name,
  needs its own garbage collection.

## 2. A returning leader re-applies its own old intents

- `recovery_views` filters what the *peers* sent.
  `ShardCommitter::recover` and `PipelinedCommitter::drain_tick` also take
  the leader's own store, unfiltered.
- The state machine's ancient gate compares the entry's **log index** with
  the cutoff (`apply_one_incorporate`). A resubmitted intent gets a new
  index, so the gate cannot catch it.
- **Sequence:** a node goes down holding pending intents, stays down past
  the 60 s dedup window, returns and becomes leader. It submits them again:
  chunk references are counted twice, and a deleted name can come back.
- This is ADR-047 Finding AA, which PART 8 meant to close.
- **Default:** apply the recovery filter to the local store too, at the
  start of a term. This shares item 4's weakness.

## 3. A write the client was told failed can appear, without its data

- The chunk fan and the intent fan run together
  (`crates/kiseki-gateway/src/mem_gateway.rs`, `try_join!`). The "chunks
  before the intent" premise in `shard_committer.rs` and
  `intent_committer.rs` is therefore false.
- A failed write's intent stays in the stores it reached. The leader's drain
  or its pull then puts it in the log. That is allowed for the metadata,
  because a failed write's outcome is unknown to the client. It is not
  harmless when the chunks missed their quorum: a failed overwrite can
  replace a good version with one that cannot be read.
- **Default:** send the intent only after the chunk quorum. This costs the
  parallel fan's latency gain, so measure it first. Restricting the pull to
  intents that could have reached `min_acks` was considered and rejected: it
  would leave behind an acknowledged write whose other holder lost its disk.

## 4. "Ancient" is a guess, and it drops real writes

- A gathered intent carries no log index, so recovery calls it ancient when
  the window has evicted and the seq predates the whole window. An
  acknowledged write that never reached the log meets that test too, when
  the leader keeps applying writes for 60 s while its pulls fail, or above
  about 20,000 writes/s per shard. (An outage without a leader is safe: the
  window only moves when a write is applied.)
- A follower whose window moved past its pending intents while it was down,
  or while it caught up by snapshot, keeps them: its self-prune goes by the
  window. Each pull then drops them with a warning, which would hide a real
  loss.
- **It can also miss.** The test uses the lowest timestamp in the window. A
  write that was applied late keeps that low, so a newer write that has
  already left the window does not look ancient. If a returning voter still
  holds it, the leader applies it again: chunk references are counted twice,
  and a deleted object can come back. The periodic pull repeats this test
  every 5 s, where only an election or a barrier used to.
- **A round that drops an ancient intent serves no read barrier** (I-V3).
  One such follower therefore makes every POSIX read and conditional write
  on that shard fail as unavailable, for as long as it holds the intent.
- **Default:** none yet. It needs a durable "already incorporated" answer
  for any seq, not a window.

## 5. A shard-base install leaves old in-memory names in front of new ones

- A write's row and name wait in memory until its delta is hydrated
  (`drain_pending`, called only from the hydrator's `poll`).
  `lookup_by_name` reads that overlay first.
- **Sequence:** a node takes a write of k, then its hydrator halts and
  installs a shard base that already covers the write. The delta is never
  replayed, so the overlay entry stays. When another node writes k again,
  this node keeps answering with its old version until it restarts.
- **Default:** after an install, drain every overlay row whose composition
  the base contains or whose delta it covers.
- **Built (2026-12-23, #535):** no read is answered from the overlay any more,
  and an install drains the rows it brings. A row whose Create and Delete were
  both folded into the base stays held. It delays reads for up to 60 s and decides
  no condition.

## 6. A synchronous overwrite can be undone in the same way

- A write on the synchronous path (NFS, FUSE) carries no perspective seq. Its
  name binding clears the seq stamp (`lww_accepts_bind`: a write without a seq
  always wins, and any seq wins over a binding without one).
- **Sequence:** an S3 PUT of name k is acknowledged but not yet in the log. An
  NFS client closes a file of the same name; its write commits first. The PUT's
  delta lands next and takes the name back. The NFS write was acknowledged later
  and is lost.
- NFS meets the barrier before its operations, except CLOSE, which is where
  buffered data is written. Read from the code, not reproduced. It needs two
  protocols writing one name within a committer tick.
- **Default:** a named synchronous write meets the barrier too, once its cost on
  small NFS files is measured.

## 7. A completion retried after a delete is acknowledged without its data

- A refused multipart completion keeps its composition id for the retry.
- **Sequence:** a completion is refused, but its intent survives and is applied.
  Someone deletes the object, which releases its chunks. The client tries the
  completion again and is told it succeeded. The object is back, and its chunks have
  no reference, so the sweep can reclaim them: an acknowledged object that cannot be
  read.
- Reproduced by the reviewer in a unit test. Rare, because it needs a refused
  completion whose intent survives and a delete before the retry.
- **Default:** none yet. The completion's identity must be known to the log, so
  that a second Create of one id after its Delete is refused (I-L16, #338).

## 8. A completion tried twice counts its chunks twice

- Each try has its own seq, so the state machine takes both and counts the chunk
  references twice (`apply_chunk_refs`). One delete releases one, and the chunks are
  never freed. Reproduced against `apply_command`.
- **Default:** as item 7: one identity for all tries of a completion.

## 9. Two deletes of one object through two nodes can release its chunks twice

- Each gateway decides from its own store whether it removed the object
  (`delete_confirmed` in `mem_gateway.rs`), and both can say yes. A chunk that another
  object shares then loses that object's reference. Read from the code, not
  reproduced.
- **Default:** release in the shard's state machine when it applies the Delete, so
  that the log decides once. This is the default already recorded for a delete the
  hydrator applies first.
