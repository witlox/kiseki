# Design, rev 2: a shard lives on its members only (D28g stage 2)

Architect, 2027-01-02, rev 2 after the review `phase-32-review.md` (A1 to A13; what it changed is in section 16). The order of all steps is `phase-32-order.md`. Proposed text for **amendments to ADR-026, 030, 033, 034, 035 and 040**. Read at `1a627c80d`. Nothing was
built, proven or run. "Default" marks an architect default. "Join design" is `phase-32-adding-a-node.md`; its needs N1 to N9 are answered in
section 12. Paths without a crate: GW = `crates/kiseki-gateway/src`, MG = `GW/mem_gateway.rs`, SRV = `crates/kiseki-server/src`,
LOG = `crates/kiseki-log/src`, CC = `crates/kiseki-chunk-cluster/src`, COMP = `crates/kiseki-composition/src`.

## 0. In short

1. **Two invariants first** (section 1): where a shard is (I-L18), and what a node without it may say (I-N11). Neither is a new safety
   lemma. Today's theorem does **not** assume that every node has every view. Two *premises of bridges* and the code under them do.
2. **Mechanism: ask a member.** The node that the client talks to keeps the whole request: identity, rights, audit record, chunk bytes, keys,
   sessions, uploads. Only the question "what do your rows say, now?" goes to a member, over an internal gRPC service between nodes. One hop.
3. **The most dangerous point is not a read.** `CC/reclaim.rs::ReclaimSweep::run_once` frees a node's copy of a chunk if no shard *hosted
   here* names it. Drop the learners without changing that, and live data is destroyed on all holders, silently, with all proofs green.
   So the background work asks members **before** the first learner goes (steps S5 to S7 before S9).
4. Nobody can tell today where a shard is without having it: the map's `members` are written when a shard is made and never again. That is step S1.
5. Steps S0 to S10 and R1. Each leaves the cluster right. Up to S8 nothing changes in production but where questions are answered from, and (R1) who gives up references.
6. **References are given up by the shard whose log removed the object, and no more by the node that sent the delete** (R1, section 5.7). The counting log takes each once, by its place in the
   other log. The memory for that is one position, not a list of ids.

### Who decides what already (no rival ADR)

| ADR | Decides | Amendment |
|---|---|---|
| 026 | 3 of N, constant groups per node | "Built in two stages" → stage 2 is the state; who is a member; where the list is (section 4) |
| 030 | small objects; orphans "only where every row is seen"; votes leave slow disks | orphans by filter and question (6.2); a vote moves as a seat (7) |
| 033 §3a, §3b | a split waits for every node; the decider reads its own replicas | waits for members; asks members (6.4) |
| 034 §2a, §2b | every node has both shards of a merge; all nodes let go | same members only; the members let go (6.4) |
| 035 | drain: a learner is there already | a seat is opened on demand, and the old replica is removed (7) |
| 040 §D6.2, §D6.3 | base transfer; "reads can be served by any node with composition state" | the second: "by any node; without the rows it asks a member" (5) |
| 042 §4, 059 D3, D7 | the edge judges, the leader is told what and not who; causal positions | nothing changes; this design extends the same rule to reads |
| 047 | an intent is taken by a node that hosts the shard | a node that does not hands it to a member (5.4) |
| 025 | quotas: "Stage 2 will have to add up nodes" | sums per shard, from the shard's leader (6.3) |
| 060 | pins are kept by nodes with the shard | a reader by a pin asks a member (5.3) |

## 1. The invariants

Status of each: "Proposed (2027-01-02, G80 to G82)".

> **I-L18** A shard's log, its rows (names, attributes, references, counts) and the bytes of its small objects are on its members only.
> A shard has three members, on three nodes that are not evicted (ADR-026), or as many as there are nodes if there are fewer. While one is replaced
> there is at most one more. This holds for every shard, the bootstrap shard and those of the audit log's segments among them. What a node
> holds in memory to answer a request, and what a client caches (I-CC rows), is no replica. A node that left a shard is not made a member of it again before it has said that nothing of the shard is left there. Who the members are is what the shard's Raft group
> has committed; the control plane's log has a copy of that (I-L15), by which others find them.

> **I-N11** A node answers about a shard only from a replica that is whole, that is the shard's, and that has met the floor of the
> read (I-V3, I-CS2, I-V5). A node without one asks a member, and passes on what the member said. If no member answers in time it says "unavailable".
> It never says "not found", shows a shorter list, a smaller sum or an older state because it lacks the shard. An answer that is made
> from several shards is given only if each of them answered. A node that is not `Active` answers no client.

**I-N11 is one row for both designs, and this is its only text.**

**Amended rows**

- **I-N3**, one sentence more: "A replica that is no member any more is removed, rows and files, only when the change that took it out is committed
  and all members of now are complete. It answers nothing from the moment that its removal begins."
- **I-C2**, one sentence more: "Whoever frees a chunk, or calls it unused, has asked every shard that can have a row for it, each at a confirmed tip. A shard
  that is silent, or that is not here, never counts as one that does not name it. An object that goes gives up each of its references once, however often its removal was sent."
- **I-L4**: "all views" are those of the members. A member that left counts like one that is left out of the round (GH #540) for as long as it may
  still answer on a confirmation that it was given.
- **I-SF5**: "every member" stays; add "and nobody else".

### Their role in the lemma index

| ID | Role | Why |
|---|---|---|
| I-L18 | **Π** | It is placement. A fourth replica, or today's N replicas, makes no clause false. §5 names placement as Π. Its two halves that are safety are elsewhere already: "never fewer than three complete copies" is I-N3, (D); "who left is no consumer" is I-L4, (I) |
| I-N11 | **ρ→I-V3** | It is how a node without the shard meets the floors. As the join design has it |

**Is I-N11 a new safety lemma under (R)? No. It is implied**, and here is how:

- (R)'s text forbids it already: "a 'not found' that no such prefix supports: a node that cannot serve a prefix must answer unavailable, not
  absent" (`specs/theorem.md` §4 (R)).
- In the model (`TheoremLemmas.lean`) every answer `.ok w v` has to be the projection of the prefix `w` of the key's shard (I_V2, second part). A "not found"
  is `v = none`. An empty store is the prefix `w = 0`, for which `none` is **right**. So I_V2 alone does not forbid it.
- The floors do. `I_CS2`: each position older than the bound is `< w`. `I_V3`, `I_V5`: `w` covers what the client had acknowledged (and, by
  `floorOK`, each finished close or fsync). With `w = 0` each is false as soon as the shard has one such entry. If it has none, "not found" is true.
- A list that is too short is an answer `none` for the key that is missing, so the same holds. Several shards: one statement for each key's shard.
- A sixth lemma in row R would be a hypothesis that no proof uses, and `verification/lemma-index.py` refuses that.

**Is the second part of I-N11 about sums and frees implied too?** Sums are not in the model (quota is policy, I-T2). Frees are I-C2, which is why I-C2 gets its sentence.

Index afterwards, both designs together: 232 now (`lemma-index.py` says so today) + I-N8, I-N9, I-N10, I-N11, I-C10 (ρ: 77 → 82) + I-L18 (Π: 71 → 72) = **238**.

**Findings** for `theorem-gaps.md`

- **G80** No row says where a shard is, and none says what a node without it answers. ADR-026 says the first, D28g stage 1 did otherwise, and nothing
  noticed. (R) says the second of "a node that cannot serve a prefix", and the evidence of I-V3, I-CS2 and I-V5 names only reads of the node's own store. → I-L18, I-N11.
- **G81** Premises of bridges rest on stage 1. `SweepAsksEveryShard` (`BridgeLogShardKernel.lean`) and `GcByKernel` (`BridgeReclaimFenceKernel.lean`) *assume* that
  all shards were asked. The code meets that only because every node hosts every shard. No gate would notice the day it does not. → a kernel that counts
  the answers, and a bridge that proves the premise from it.
- **G82** Nothing says what a replica is after it left: whether it may answer, when it may be deleted, whether it is still a consumer. → I-N3, I-L4.
- **G83** `RowsCount` (`BridgeLogShardKernel.lean`) *assumes* that the log counts what a shard's state names. A decrement has no identity (`LOG/raft_store.rs::DecrementChunkRefcount`), so nothing in
  the log keeps a second one out. Today one node's memory does. Open since 2026-12-22 (`specs/escalations/2026-12-22-late-and-stale-intents-vs-deletes-and-failed-writes.md` §9). → R1.

## 2. The proofs

**Does the theorem assume that every node has every view? No.** `TheoremModel.lean`: `Derived` is `{shard, w, content}`. It has no node. `Sys.copies` is a number for
each group. Nothing says how many views there are. So no file of the theorem's core changes for stage 2 (the join design changes some for G78).

### What speaks of members, learners or every shard

| Lean | Says | Under stage 2 |
|---|---|---|
| `bridge_I_L4_members`, `bridge_I_V1_members` | every view that answers belongs to one of `members t s`, a parameter | the statement holds as it is, with fewer members. Reword "voters and learners". The premise `hderived` has to be true of one that **left**: it still has a view. Bound for it as in GH #540 (I-L4 above) |
| `bridge_I_X3` | a majority of the voters holds the base | unchanged |
| `bridge_I_N3`, `floor_holds` | each step keeps the copies, or is a removal that the kernel allowed | one more kind of step: a replica that is no member goes |
| `bridge_I_C2_kernel` | premise `SweepAsksEveryShard` | premise becomes a theorem, from the new kernel |
| `bridge_I_C2`, `bridge_I_C2b_sweep` | premise `GcByKernel`: the count is positive while anything names the chunk | the count comes from the answers; same kernel |
| `bridge_I_C2b` | `reclaim_permitted(holds, behind)`, each node for itself, by the control plane | unchanged: every node has the control plane |
| `bridge_I_V3`, `bridge_I_V5` | `w` of the view that answered, whichever that is | unchanged but for the new argument. They already fit an answer of another node |
| `bridge_I_CS2` | the view had caught up within the bound | unchanged. A member's answer to another node meets the stronger barrier (5.2) |
| `BridgeDecoupledAckRaft`, `BridgeTopologyDrainAndMerge`, `BridgeHydratorCompactionGap` | voters | expected unchanged, as they speak of voters. **Not read through**; S0 has to check |

### New or changed proven functions, each with its caller

| Function and unit | True if | Called by |
|---|---|---|
| `replica_may_answer(open, halted, leaving, applied, required)`, **in place of** `posix_read_floor_met`, in `view_pin_kernel.rs` | `open && !halted && !leaving && applied >= required` | `MG::await_applied` for the node's own rows, and the member's handler of each question |
| `all_answered_and_none_names(shards, answered, naming, moved)`, `reclaim_fence_kernel.rs` | `shards == answered && naming == 0 && moved == 0` | `ReclaimSweep::run_once`, `OrphanSweep::free`, before each free; eviction (6.4) |
| `replica_may_go(tip, ended_at, is_named, complete, seats)`, `node_drain_kernel.rs` | `tip >= ended_at && !is_named && complete >= seats` | the worker that removes a replica (7.3) |
| `seat_may_be_added(voters, learners, rf, leaving_there)`, `shard_topology_kernel.rs` | `learners == 0 && voters <= rf && !leaving_there` | the control plane when it applies `MoveSeat`, and the shard's leader before each `add_learner` |
| `given_up_once(mark, prev, upto)`, `shard_kernel.rs` | `prev == mark && upto > mark` | the state machine of the shard that counts, when it applies `GiveUp` (5.7) |

`moved` is how many shards gave or took rows since they answered (6.1). It turns answers from several instants into one instant. `leaving` is the mark of 7.3, `ended_at` the place of
the entry that ended the seat in the control plane's log, `tip` how far this node had confirmed that log when it read `is_named`.

### What the proofs take as given (A12)

Each becomes a hypothesis with this name in its bridge, a row in `enforcement-map.md`, and a planted bug.

| Hypothesis | Says | Evidence | Planted bug | Could a better kernel close it? |
|---|---|---|---|---|
| `MovesAreCounted` | each split and merge raises a number in the log of the shard that gives and of the one that takes, in the entry that moves the rows | state machine, tests of `begin`, `SealCounts`, `TakeCounts`, birth | the taker does not count | It **replaces** "no row changed its shard between the answers", which is a theorem from it and `moved == 0` |
| `ListIsWhole` | the list of shards was read at a confirmed tip, and after the chunk was marked | scenario: a bucket made while a node is cut off | the list from before the mark | Partly. A shard born by a split is seen by `moved`. A new bucket's is not |
| `MarkCoversTheDisk` | the mark "leaving" is durable before the first row goes, and is removed after the last file | test that stops the worker after each batch | open in spite of the mark; mark removed first | No. It is about the order of writes to a disk |
| `SaidAtTheTip` | `tip` and `is_named` are from one reading of the control plane | one function returns both | `is_named` from before the confirmation | Closed as far as `tip >= ended_at`; that both are from one reading stays |
| `OlderWritesDecided` (was `hintent`) | no write from before `since` comes any more, by the clock of the **member**, and a write that took longer asks again | `is_decided_up_to`, `dying.rs`, the scenario with a clock ten minutes behind | `since` of the asker taken as it is | The floor half yes, as `floor >= since` with I-L16. The half that a writer asks again rests on code |
| `RowsCount` | the count of a chunk is the number of references in the rows | R1 | the entry is applied twice; a memory of size 1 | The half "given up once" is closed by `given_up_once`. The half "counted when it was added" stays (the same entry does both) |
| `AnswersAreFresh` | nothing is freed on an answer older than 60 s (`ASK_AGAIN_AFTER`) | the sweep's own steady clock | no limit | Yes, as one more argument `age <= limit`. **Do that in S5**; then only the clock is assumed |

`GcByKernel` speaks of the whole chunk. It stays for that, and says nothing of one piece. The join design's `bridge_I_C2_surplus` gets its own statement with pieces.

### Lean files that change

| File | Change |
|---|---|
| `inplace_view_pin_kernel/Spec.lean`, `Proof.lean` | `SatisfiesIV3ReadFloor` takes the five arguments; `ok = true ↔ (open ∧ ¬halted ∧ ¬leaving ∧ required ≤ applied)` |
| `theorem/BridgeViewPinKernel.lean` | the copy of the predicate; `bridge_I_V3`, `bridge_I_V5` take its second part; new `bridge_I_V2_answer`: if a whole replica is one of `derived`, and the answer is its content, then I_V2's second part holds for the read, whichever node passes it on |
| `inplace_reclaim_fence_kernel/Spec.lean`, `Proof.lean` | the new predicate (the join design adds `surplus_piece_may_go` beside it; do both in one go) |
| `theorem/BridgeLogShardKernel.lean` | `unmoved_answers_are_one_instant` (from `MovesAreCounted`); `sweep_asks_every_shard`: distinct answers, all from shards in use, as many as there are, so each shard in use is among them (a pigeonhole lemma on lists, about 20 lines, core only). `bridge_I_C2_kernel` takes that in place of the premise. New `bridge_refs_given_up_once`: from `given_up_once`, each place in a log is applied at most once. It gives its half of `RowsCount`. Comments on members |
| `inplace_node_drain_kernel/Spec.lean`, `Proof.lean`; `theorem/BridgeNodeDrainKernel.lean` | `replica_may_go`; a fourth case in `DrainByFloor`; `floor_holds` and `bridge_I_N3` cover it |
| `inplace_shard_topology_kernel/Spec.lean`, `Proof.lean` | `seat_may_be_added`. No bridge: I-L18 is Π. `MarkCoversTheDisk` is what (R) leans on there |
| `inplace_log_shard_kernel/Spec.lean`, `Proof.lean` | `given_up_once` (R1) |
| `theorem/TheoremLemmas.lean` | docstrings of I-N3, I-C2, I-L4, I-SF5 by `gen_lemmas.py`; no statement changes |
| `verify.sh` (`REPLAY_DECLS`), receipts of five units, `verification/README.md`, `specs/theorem.md` §5, `enforcement-map.md` (I-V2, I-V3, I-V5, I-CS2, I-C2, I-N3, I-L4) | entries. The evidence rows must name the remote path too, or ENFORCED no longer says what runs |

Each bridge has to **fail** with `True` for its kernel, as the others do.

## 3. Inventory

What is right only because every node has every shard. "Without" is what today's code does if the replica is not there, from reading it. How bad: **L** live data lost,
**W** silently wrong, **S** something stops for good, **U** unavailable for clients, **K** space or a count leaks, **–** nothing.

### 3.1 Requests

Every read first meets a floor (`MG::await_applied`, `await_object_read_floor`, `await_posix_read_floor`), and that walks **all** shards of the namespace (`namespace_read_shards`).
`ShardNotFound` is retried until the budget ends. So one shard that is not here makes the whole namespace 503, names in hosted shards too.

| Area | Evidence | Without | |
|---|---|---|---|
| S3 GET, HEAD, LIST | `MG::named_row`, `named_rows`, `list` | 503 | U |
| S3 PUT | `GW/mem_gateway/changes.rs::rights_to_store`; `LOG/raft_shard_store.rs::put_intent_and_fan` starts with a copy in the node's own intent store | 503 | U |
| PUT with a condition, DELETE, flush, create, rights of a file | `GW/logged_change.rs::ChangeSender::send`: append is forwarded, then it waits for the **own** hydrator and reads the outcome in memory | outcome "unknown", references never given up | U K |
| S3 copy | `GW/s3_server.rs` | 501, not built | – |
| Multipart | parts and state in the memory of one node (`COMP/multipart.rs`) | as today: 404 at another node. **Wrong already today**, see 13 | – |
| Bucket rights and policy | in the control plane, but behind the floor of all shards (`MG::namespace_policy`) | 503 | U |
| Rights of a name | `GW/mem_gateway/asked.rs::look`: lists of the directories above, **which can be in other shards**; one instant of one store (`COMP/look.rs`) | 503; wrong if the rows came from nodes without the check of positions | U, W |
| File or object by id: NFS and pNFS handles, native handles, delete by id | `MG::find_file`, `row`, `current_name`. An id does **not** say its shard | 503; "not found" where a caller has no floor of its own: `fate`, `write_judged` with `continues`, `leases.rs::shard_with`, `looks_made`, `is_over` | W |
| NFS, FUSE, native POSIX | the same calls through `GatewayOps` | `NFS4ERR_DELAY` for ever, native "unavailable" | U |
| pNFS data server | `GW/pnfs_ds_server.rs::op_read_ds` needs name, rights and row; a layout names every node (`GW/pnfs.rs`) | DELAY, or STALE if the name is not found | U |
| Leases | leader by aux call; its address only through a hosted replica | `ShardNotFound`, 503 after 10 s | U |
| Versions, kept objects | `GW/mem_gateway/replaced.rs` leader only; list of unnamed objects `unnamed.rs` | sweep fine; list 503 | U |
| Read pins | `COMP/pinned.rs`: a state in the memory of each node with the shard | "another one may have" 503 | U |
| Object staleness | `MG::confirm_shard` remembers a confirmation for the bound; `dropped` does not clear it | "absent" from rows that were just removed | W |
| Small objects | `MG::inline_from_member` asks members, known only from the replica | not found here | U |
| Places of moved chunks | `kiseki-common/src/placement_overrides.rs`, fed by hosted shards; only what is **not** at the computed place is in it, and each process computes from its own list | a whole chunk is called lost, after any drain or growth; a write looks for the copy to share at the wrong nodes | W |
| Inline threshold | `SRV/inline_threshold.rs::tell_gateway` feeds the gateway from the own log | falls to the default | W small |
| Maintenance mark by shard | `MG::take_edit` without a row asks without a shard | the mark is not seen; the log still refuses | – |
| Quota | `GW/mem_gateway/quota.rs::has`: sums of the own rows, **no floor** | too small a sum, so the limit does not hold | W |

### 3.2 Chunks and keys

| Area | Evidence | Without | |
|---|---|---|---|
| **Freeing of unused chunks** | `CC/reclaim.rs::run_once`, `is_referenced`; shards from `hosted.shard_ids()` (`SRV/runtime.rs`, GH #36 block). No check against the map | shard A here drops its last reference, shard B elsewhere still has one: **the copy is freed**, by each holder for itself. Needs two objects of one tenant with equal content in two shards | **L** |
| Hearing of a dead chunk | `take_tombstoned_chunks` of hosted shards | a holder outside the shard never hears | K |
| Orphans | `SRV/orphan_chunks.rs::all_shards` refuses if a mapped shard is not here | never frees again. If someone only took the check out: **all** copies of other shards after 24 h | K, (L) |
| Scrub | `CC/scrub_scheduler.rs::run_once` by rows of hosted shards | the members do it: right, and less work twice. `repair_one_chunk`: "not found" | – |
| A device that fails | `SRV/devices.rs::store_again`, `may_go` | no row: waits a day, then forgets the record, or calls it lost | S |
| Small bytes | `SRV/small_reclaim.rs`: goes if no row here names it | right, if only members have small bytes | – |
| Missing small bytes | `SRV/payload_repair.rs::missing_here` | false "lost" in the log, if the shard it was split from is not here | W small |
| Key retirement | `SRV/reseal/count.rs` counts the own disk: right. But `OnThisDisk::look` calls files of a shard that is not open `unexplained`, and dead chunks that nobody frees stay under the old key | never ends | S |
| Writing chunks anew for it | `CC/reseal.rs::keep`, `drop_older` take places from hosted shards | the places of another shard's row are not seen; a row can lose its pieces (EC, rows that differ) | (L) |
| Shred | nodes drop the key after 60 s; the check asks the control plane | nothing | – |
| Holds | control plane, on every node | nothing | – |
| `all_caught_up` follows the children of a split | `CC/reclaim.rs` | an error while a child is not here: reclaim, small bytes, orphans, devices and reseal of this node stop | S |
| Slabs | no chunk row at all; only the orphan search sees them | see orphans | – |

### 3.3 Where shards are, and who decides

| Area | Evidence | Without | |
|---|---|---|---|
| Opening | `SRV/cluster_control/store.rs::dispatch_hook`: every node opens every shard, also after a restart (`rehydrate_gateway_namespaces`) | – | – |
| Member list | `ShardSnapshot.members`: written by create and split only. Drain, mover, forced removal do not write it | wrong since the first drain | W |
| Learners | `LOG/raft/openraft_store.rs::ensure_learners`, twice a second | the only way a member is ever added | S |
| Split | `SRV/split_driver.rs::lack`: every node says `HasShard` | every split is given up after 30 s | S |
| A split or merge that the control plane's leader judges for another node | `SRV/storage_admin.rs::are_its_voters`, `is_decided` | refused | S |
| Splits and merges by themselves | `SRV/by_itself/`: counts, rates and voters from the own replicas | too late, wrong, or held for ever | W S |
| Merge | `split_driver.rs::can_take`: every voter of the upper has the lower | given up | S |
| Closing a merged shard | `SRV/closing.rs::lets_go_of`: every node says yes | never closes; holds all merges by themselves | S |
| Drain | `drain_driver.rs::plan` promotes a learner that is there | no replacement, aborted after 30 min | S |
| Eviction | `drain_driver.rs::Slots::read`: `unseen` if a shard has no view here | every drain aborted. If someone only took `unseen` out: a node goes with live chunks on it | S, (L) |
| Votes leave slow disks | `SRV/by_itself/moves.rs::next` needs a fast learner | never moves | S |
| Forced removal | `cluster_control/forced/admin.rs::listing` local views | shards missing in the list | W |
| Caps and order of drains | `SRV/drain_queue.rs` assumes that all leaders see the same | too many at once | W |
| Web page, `kiseki-admin shards` | `panels.rs::shards`, `storage_admin.rs::list_shards`: of this node | titled so; no page shows all. `how_many_files_fit` says "Every node has all of it" | W small |
| Room for a bucket | `SRV/bucket_maker.rs::who_takes`: all nodes need room for all its shards | refused too early | W small |
| Files of a replica that left | nothing deletes them. `LOG/raft_shard_store/leftovers.rs` only for an id that is never used again, and not the rows | disk never gets free | K |
| A restart | opens all shards, also those it was removed from | comes back as a former voter | W |

## 4. Where the member list is

**The truth is what the shard's Raft group committed. The control plane has a copy, by which others find the members.** (N3)

- New commands at the end of `ControlCommand`: `MembersAre { shard, at, members, learner }`, `MoveSeat { number, shard, from, to, why }`, `SeatMoved { number, shard, .. }`,
  `SeatGone { number, shard, node }`, `SeatsOnly` (section 9). `at` is the log id of the membership entry; an older one than the recorded one does nothing.
- The snapshot gets one field, left out while empty: shard → members, `at`, the move that is under way, and **who is leaving**, each with the number of the move that ended its seat. It holds **every** open shard, also the bootstrap shard, merged and prepared ones.
- **Each shard's leader** compares its committed membership with the record on the tick that it has (`run_supervisor_loop`), and sends `MembersAre` if they differ. So a change that a crash left unrecorded is recorded by the next leader, and the lists
  that drains made wrong are put right the first time it runs.
- **Who goes first:** a new member is in the record (`MoveSeat`) *before* it gets anything. An old one leaves the group *before* it leaves the record (`SeatMoved`).
- **Leaving (A1).** `SeatMoved` turns the old seat into "leaving". It stays so until that node says `SeatGone` with the same number: nothing of the shard is there any more. Until then `MoveSeat` to that node is refused **when it is applied**, whoever
  asked, and no planner proposes it. Being evicted ends it too, as that number never comes back. A node that lost its disk says `SeatGone` at its start, for what it does not have.
- **An old record does no harm.** One seat changes at a time, so two of any three that are named are members. Who is asked and is none says so, with the members that it knows; the asker tries the next,
  and looks at its control plane again. If the named ones all say no, it asks each node `HasShard` once, one such round for each shard at a time and not one for each request. After that: unavailable.

## 5. Requests: ask a member

### 5.1 The choice

| | (a) send the whole operation to a member | **(b) ask for rows, do the rest here** | (c) redirect, or clients that know |
|---|---|---|---|
| Who asks and what they may | identity has to cross, and be believed. NFS (`AUTH_SYS`, krb5 sessions), S3 and native each differently | nothing about the user crosses. Same rule as for writes: "the leader is told what to append, and not who asks" (`GW/native/proxy_client.rs`) | no change |
| Audit (I-NG7: once, at the edge) | written at the edge or at the member? Two places can both or neither do it | at the edge, as today | no change |
| State in memory: NFS sessions, opens, locks, write buffers, uploads, `Sends`, rooms | cannot cross; several methods of `GatewayOps` take live objects (`Taken`, `Arc<Room>`, `&Sends`) | stays | no change |
| Large bodies | cross twice | do not cross: every node reads and writes chunks by their places | no change |
| A rights look, a listing, a by-id call over shards with different members | no node has them all, so **(b) is needed anyway** | each shard is asked | the same gap |
| NFS, pNFS, plain S3 clients | fine | fine | **cannot**: NFS has no redirect for this, and S3 clients do not follow one on reads well |
| Cost | one hop with the body | one hop for each look; small bytes one more | none when it works |

**Recommended: (b).** (a) would be a second way for everything and would still need (b). (c) is a speed-up on top, for later: the native topology could name members.

Also turned down: *all shards of a bucket on the same three nodes*, which would make (a) possible. Then one bucket never grows past three nodes, and a new node does not help a full one.
*Learners on demand for the buckets that a node serves*: that is the cluster-wide copy again, with a cache's problems.

### 5.2 The questions

Service `ShardRows`, a new `.proto` beside `log.proto`, on the data port that `LogService` uses, with its client in the `ProxyClient` that exists. **Only a certificate with the fabric role is heard, and only if it is that of a node in the cluster's
list: one that is evicted is refused** (default: also in a profile without TLS, as far as that can be told there).

| Question | The member does | Answer |
|---|---|---|
| `Look { shards, names, seen, for_write }` | barrier, `replica_may_answer`, then `rows_named` | rows, `applied`, cuts, what was given away, **the place of every chunk** as the row has it, the member's floor plus lag (A5). For a write also: threshold, maintenance; it waits for room in the backlog first (`await_backlog`, before the sequence is given) |
| `Below { shards, prefix, after, at_most }` | the same, `rows_wanted` | a page of rows in the order of the names, and whether there are more |
| `ById { shards, files or objects }` | the same | rows with names, or "not in these shards at `applied`" |
| `Outcome { shard, entry or change }` | waits until it applied the entry | outcome. It says nothing of references (5.7) |
| `Positions { shards }` | barrier | of each shard `applied`, cuts, what it gave away (5.3) |
| `PutIntent { shard, sealed intent }` | `put_intent_and_fan`, unchanged | stored, or why not, with the type of the error kept (`KeyOutOfRange`, maintenance, quorum) |
| `ByPin { pin, .. }` | as `Look`, `Below`, `ById`, at the kept state | as above |
| `Counts`, `ChunkUse`, `Moved`, `LivingIds`, `MayBeDead`, `StandsOf`, `GivenUpTo` | sections 5.7 and 6 | |

Rules for all of them:

- **The member meets the floor, not the asker.** It always takes the read barrier (I-V3's) for a question from another node, also for an object read. So a PUT that was acknowledged through any node is in the answer, and there is
  no memory of confirmations and no "written here, not applied yet" for shards that are elsewhere. That is stricter than I-CS2 asks for, and needs one rule and not three. Barriers asked at the same time share a round, as they do today.
- **The leader is asked first**: for it the barrier is the cheapest. If it is not known or does not answer, the other members in turn. All of that within the request's budget; then unavailable.
- **One hop.** The handler answers from its own replica or says `NotAMember { members }`. It has no client, so it cannot ask on.
- **Rows go as they are stored**: names and attributes sealed (I-L7, I-K2). The asker opens them with the tenant's key, which each gateway that serves the tenant has (D26c, I-O3). For a prefix the member opens the names itself; it has the same right to the key.
- **"Computed" has no meaning between nodes (A2).** After a growth each process computes from another list, and in another form (three copies, or EC 4+2). So a place is always sent, and a reader goes by it and by nothing else, for the rows that it has itself too.
- **The clock comes with the answer (A5).** `settled_ms` follows the floors of the shards that are here (`LOG/raft_shard_store.rs::FloorRounds::prune`). A node without seats has none, and a clock that is behind gives its writes sequences that are refused. So each answer has the member's floor plus
  lag, and the asker raises its own `settled_ms` to it. A write looks before it gets its sequence, so it has had at least one answer. The floor is the clock of a majority, so one wrong clock cannot push it ahead.
- A question names the tenant and the namespace, and a row of another tenant is never in the answer (I-T1), checked by the member **and** by the asker.
- A member answers so many questions at once (default 1,024) and says "busy" above that, which is "unavailable, try again". Metric by question, by answer, and time.
- A question that the member does not know (older version) is an error, never an empty answer.

### 5.3 The seam in the code

Today a gateway method meets the floor and then reads the store in a second call. That is where "no row" could come from a store without the rows. Both become **one async call** `ShardReads::{look, below, by_id, by_pin, outcome}` that gives rows *with* the
positions at which they are true. Two implementations: this node's store (today's code), and the questions. Nothing in the gateway may call the store's reads past it (a small gate, by name, as for `cfg.raft_peers` in the join design).

- **Rights over several shards (ADR-059 D7).** Today: one instant of one store, and a check that each position that a row names is applied; else `Looked::Behind`, and look again. With rows from several nodes the instants differ. The check is what makes it right, not the
  one instant: for each row, every position that its writer had seen must be at or below what *that shard's* answer says it has applied. `COMP/persistent/storage.rs::Instant` (`applied`, `given`, `gone`) is a trait already; the answers implement it, and the same check runs. If it says "behind", the
  shards that are behind are asked again with that position as `seen`.
- **Each look has the position of every shard of the namespace (A4).** Only the shards that can have a row that is wanted are asked for rows. All others are asked for their position. `seen` has them all, so a change says what its writer had seen everywhere. `changes.rs::positions` decides "there is only one log" **by the map** and not by how many
  answers there are. A position that a row names, of a shard that gave none, is "behind", never "fine".
- **What that costs is bounded by rounds and not by requests:** `Positions` for a namespace is one question in flight from each node. Who comes while it is under way waits for the next one, which began after they came. So it is as good as their own.
- **A split between two answers.** S answered after the cut (row gone), N before its birth (row not there yet): S says what it gave away and at which position, N says that it is not there yet, so it is "behind", never "not found". S before and N after: both have the row; N's counts.
- **Ids.** A handle says no shard, and a split moves files, so a shard in the handle would be wrong later. `ById` goes to each shard of the namespace, one question for each *node* that leads some of them. **No memory "file → shard" in the first version.** "Not found" needs a "no" of every shard, at positions that fit each other by the rule above. A bucket that is used as a file system has one shard (ADR-033 §3b), so it is one question there anyway.
- **Pins.** Making and ending a pin goes to the leaders, as today, by the record of members. Reading by one asks a member of each shard; each member with the pin's entry has the state. A member that came later does not: the next one is asked.

### 5.4 Writes

1. Look (`for_write`): rights, what is there, threshold, room. 2. Chunks go to their places, by this node, as today. 3. A plain PUT: `PutIntent` to a member, leader first. Its copy is the "own" copy of ADR-047, and that ADR's rule on old memberships runs there unchanged. 4. All else: the change is appended
through the leader (`AppendForwarder`, exists), then `Outcome` is asked. The references are given up by the shard (5.7).

- `Outcome` may be asked of any member and as often as one likes. It only tells. With R1 nothing hangs on who was told, or on how long anybody remembers that (A3).
- A repeat to another member has the same sequence, and the log takes it once (I-L16).
- If nobody knows the outcome any more: unknown to the client, as today. No reference leaks by that any more.
- **Leases**: as today, by the leader; only its address comes from the record.

### 5.5 Small files (question 5)

The row says "small". The asker calls the members' `inline_payloads` (exists: `LOG/intent_sync.rs`), the one that gave the row first. The bytes are sealed. **The asker keeps none of them**: not on disk and not in the small store. If no member has them: unavailable while one is silent, lost only if all say that it may not be had (I-SF5). Cost: one more round trip. Sending them along with the row
is a later speed-up.

### 5.6 More than one shard (question 3)

| Case | Rule |
|---|---|
| Bucket with several shards | each shard has its members; nothing ties them together |
| Listing | one page from each shard after the same name, merged by name, cut at the page's length. All must answer, else the page is "unavailable". As today, two pages are two reads (C6) |
| Rename to another shard | refused, `EXDEV` (`GatewayError::CrossShardRename`), I-L8. Unchanged |
| A transaction over two shards | there is none in the product. A write's rights and its own row can be in two shards: that is the look above, and the positions go along with the change, to be judged when it is applied |
| Removing a directory | asks `Below` of all shards, and the positions go along, as today |

### 5.7 Who gives up references (A3, step R1)

**What there is.** `LOG/settled.rs` (ADR-047 R3-1) takes an intent once: at or below the floor F nothing enters, above it a set says what did. That memory is exact, and bounded by F. **It does not fit a decrement as it is.** F is ten seconds behind the clock, and a release can come
600 s later (`GW/logged_change.rs::APPLIED_LATE`) or wait for the end of a merge, which has no limit (`once_they_are_there`). Below F it would be refused, and each late one would be a leak. To keep the ids until no sender can come any more needs to know when that is, and nobody does.

**So the id is a place in a log, and releases go in the order of that log.** Then one number remembers all that came before, for ever:

1. When a hydrator applies an entry of shard R that takes an object away, it writes in the **same batch** a row "to give up": (R, place of the entry) → chunks, and the shard C that counted them (`Composition.refs_in`, today `Removed.counted_in`). All members of R do. The place and the list of chunks follow from the log, so they are the same on each. **Whether they go does not:** `released_with` also asks whether the bucket is versioned, and that is the control plane's, which two members can have at different times. So the row always has the whole list, and **the leader decides once, when it sends the first chunks of a place**: `GiveUp`
   then says "none of this place" or begins with them. Who leads next goes on from the mark and does not decide again. An entry for a change that was sent twice removes
   something once, so it gives one row (today's `Outcome::Made`).
2. **R's leader** sends them to whoever counts for C now (`who_counts`): `GiveUp { from: R, of: C, prev, upto, chunks }`, in order, up to 4,096 chunks in one entry (default). `upto` is (place, how many of that entry's chunks).
3. The log of the counting shard takes it if `given_up_once(mark, prev, upto)`. The mark is kept for each pair (R, C), in the same apply as the counts, and is in the snapshot. Else it answers with its mark, and the sender goes on from there.
4. Each member of R removes its rows "to give up" at or below the mark (`GivenUpTo`, asked once a minute).

- **How much is remembered:** one position for each pair (shard whose log removed, shard that counted). The bound is exact: what can still come is above the mark, and what is at or below it is refused, whoever sends it and however late. **A mark is never removed, also not when R is closed**: without it a late first batch of R would be taken again. So it costs some 60 bytes for each shard that was ever split or merged away.
- **Merge.** While counts are being taken, the sealed shard answers `CountsElsewhere`, and R tries again later. It can wait as long as it takes, as the rows are durable. The marks go along with the counts: a new command `TakeMarks`, before the last `TakeCounts` (no new field in that one). As a mark names C as well, the marks of two shards never mix. A merged shard is closed only
  when it has no row "to give up" (`closing.rs::lets_go_of`).
- **What goes away:** `release`, `release_late`, `GivenUp`, `WAITING`, `RemovedLately`. And with them the leaks of today: a sender that dies, an append whose answer is lost, a node whose base came from another. Two deletes of one object (§9 of the escalation) are two entries, and the second removes nothing. An object with thousands of chunks costs a few entries and not one each.
- **A cluster of one node** has no such log, and keeps its way.
- **The switch.** Each shard's log gets an entry `GivesUpByItself` once every node knows it (section 9, 1). Entries before it are released by their sender, those after it by the shard. Every hydrator sees the same place, so nothing is released by both.

## 6. Background work

### 6.1 Is this chunk used?

`ChunkUse { shards, chunks: (tenant, id), since }` → for each: has a living row or one that a pin keeps; all places that living rows give it; is there a dead row; does an object name it as a slab; and, for each shard, "no write from before `since` can still come" (`is_decided_up_to`) and the lowest pin. Answered after the barrier, by the rule
of today's sweep, with today's code (`is_needed`, `all_decided`), only on the member.

- **Which shards:** all that the control plane has at a confirmed tip: maps, merged ones that are open, prepared ones, the bootstrap shard. Grouped by leader. Up to 1,024 ids in one question.
- **`since` is taken by the member's clock (A5):** it uses the later one of `since` and its own floor plus lag, and says which it took. A node that is behind cannot ask from the past.
- `ReclaimSweep` keeps its steps and their order (mark, grace, look, `then`, look again, `free_dying`). Only "here" becomes "asked", and the free needs `all_answered_and_none_names`. One silent shard: nothing that it could name is freed in this pass, with the shard's name in the log after 10 minutes.
- **Who hears of a dead chunk.** Each member's sweep takes its tombstones as today, and tells the nodes that the dead row names: `MayBeDead { (tenant, id).. }`. That is a hint and no permission: who gets it marks the chunk and asks. Three members tell it, so one that is down costs nothing. A hint that is lost for good is found by 6.2.
- **A split or merge while it asks (A6).** Each answer says how often that shard gave or took rows so far, and to whom. A receiver that is not in the list is asked too. **After the last answer all are asked that number once more** (`Moved`, one light question for each leader). If one differs, or does not answer, the pass decides nothing for what it asked. So all answers
  are true at one instant, whichever way rows moved. It is today's guard of `drain_driver.rs::chunk_rows_by_shard` (`gone_to` before and after), for all who ask: sweeps, devices, orphans, eviction.
- An answer older than 60 s (`ASK_AGAIN_AFTER`) permits nothing.
- Devices, `payload_repair`, `CC/reseal.rs::keep` and `drop_older`, `repair_one_chunk`: the same question.
- `all_caught_up` leaves out a child that is not hosted here when it is used for *this node's own rows* (small bytes, devices). For chunks it is not used any more.

### 6.2 Orphans

To ask about each chunk of a disk is too much: 10 million ids × up to 256 shards a day, on each node. So the other way round:

1. Each shard's leader goes once a day over its rows, and makes **one filter for each node**: all ids, living, kept by a pin, or as a slab, whose row places something there (about 10 bits for each id, the day's seed), as of a barrier. `LivingIds { shard, day }` gives the asker its own.
2. A node holds its ids against its filters of **all** shards, one shard after the other. What is in none is a candidate. One shard without a filter: no candidates in this round.
3. Candidates wait their 24 h as today, and then go through 6.1, one by one. The filter never permits a free; it only saves questions. An orphan that a filter hides by chance is seen with the next seed. Filters by node and not one for all: at 100 nodes each holds about 3 to 6 of 100 ids, so sending all ids to all would be some 20 times too much.

The same round finds pieces that are used but not placed here (they are candidates, and 6.1 says that they live); the join design's `SurplusSweep` can take them from there.

### 6.3 Sums

Sums are kept for each namespace on each node (`COMP/persistent/fjall.rs::counts`). To add up members would count rows three times. So they are kept **by shard and namespace** (a new keyspace name; the old one is dropped and counted anew, which the code can do: `count_anew`). Each shard's leader
gives its own in the round that asks all nodes each second (`SRV/quota_counts.rs`). The gateway adds one number for each shard. No number for a shard: growth of that tenant is refused as "unavailable", as it is today for terms that are not known; what exists can be read and removed. Overshoot: as today, about a second of writes at each node.

### 6.4 Deciders

`StandsOf { shards }` → of each shard that the node **leads**: voters, learners, rows, bytes, write rate, splits and merges under way, how many living rows place a piece on node X, whether counts are being handed over. One question for all that "the leader of the control plane reads its own replicas" does now.

| Who | Afterwards |
|---|---|
| Split | the new shard gets the members of the old one. Only they open it, and the split waits for **them** (`lack`). The parts that no cut is without are on the same three nodes, as `give_rows` needs |
| By itself | counts, rates and voters by `StandsOf`; a shard without an answer is left alone |
| `are_its_voters`, `is_decided` | the same, asked of the shard's leader at once |
| Merge | **only if both shards have the same members** (default). By itself: others are not looked at, and a metric says how many. By command: refused, with "move shard X to nodes 1, 2, 3 first: `kiseki-admin shards move`". To bring them together by itself: later |
| Closing | the members of both shards say yes. Who has neither is not asked |
| Eviction | each shard's leader says "no seat, no living piece on it", with the guard of 6.1 (`Moved`), so a merge between two answers counts as "not yet". A shard that does not answer: not yet |
| Room | `bucket make`: each shard's members need room for it, not all nodes for all |
| Drain queue | the number of changes under way is in the control plane (`MoveSeat`), so the cap is the cluster's, and no longer each leader's guess |
| Web, admin tool | "Shards" shows all, from the record, with the members; figures from each leader, "no answer" where there is none. `shards show` goes to a member |
| Key retirement | files of a replica that is being removed are explained; they end with 7.3 |

## 7. Moving a shard (question 6)

**Exists:** base transfer over the Raft port, from any member (ADR-040 §D6.2, `COMP/base_transfer.rs`); small bytes fetched afterwards (I-SF5); promotion only when caught up *and* with the base (`plan_keeping_base`); removal by the proven floor, with the leaver's intents sealed and brought in
(`seal_and_remove_member`); caps (`migration_within_concurrency_cap`). **Missing:** choosing and opening a target, the record of a move, and removing what is left.

### 7.1 One seat at a time, a move with a number

| # | Step | Who | A crash after it |
|---|---|---|---|
| 1 | `MoveSeat` recorded; audit record first (I-A7) | leader of the control plane | the move is there; everybody goes on from the record |
| 2 | target opens the shard, empty, **unless the mark of 7.3 is there** | target, by the record at a confirmed tip (and not entry by entry while it replays), and at each start | it opens it again |
| 3 | `seat_may_be_added`, then learner | shard's leader | next leader sees a move without a learner |
| 4 | base, log, small bytes; under a hold also those without a row (7.3) | target | goes on; `HydratorHalted` rules as today |
| 5 | vote: 4 voters | shard's leader, `can_promote_caught_up_learner` and the base | goes on |
| 6 | old one out: 3 voters | shard's leader, `voter_removal_keeps_floor`, `seal_and_remove_member`; leadership handed over first if the old one leads | goes on |
| 7 | `SeatMoved` with the committed membership; the old seat is "leaving" | shard's leader | next leader, by the comparison of section 4 |
| 8 | the old replica goes (7.3), then `SeatGone` | the old node | goes on at the next start |

Complete copies: 3, 3, 3, 3, 4, 3. Never fewer. (If the seat of a **dead** member moves: 2, 2, 2, 2, 3, 3. While there are four voters and one is dead, the other three are all needed. It lasts as long as step 6, and is so today.) A target that dies before 5: the move is ended (`SeatMoved` with the old members) after the drain's 30 minutes without progress, and another target is taken.
A drain is the same move with the reason "drain"; `plan` stays the decider of 5 and 6. A member that lost its disk leaves first, as today, and gets its seat back by steps 2 to 5.

### 7.2 No more learners by themselves

`ensure_learners` adds only the one that a move names, or a member of the record that is missing from the group (lost disk). A demoted voter (`take_vote`) does not stay as a learner.

### 7.3 Removing a replica (N2)

On a node that has something of a shard, in this order, by one worker, one shard at a time. **The worker and whoever opens a shard share one lock for each shard, and who opens looks for the mark under it:**

1. The record, at a confirmed tip that is not before the end of this seat, says "leaving" and does not name this node, and the shard's leader says that all members are complete: `replica_may_go`. What may go while there is a retention hold: below. While a member is down or behind, it stays. That costs room and nothing else.
2. Write the mark "leaving", with the number of the move, into the composition store, durable. From here the replica does not answer, and is not opened. Forget confirmations, places and pins of the shard.
3. `retire_shard`, hydrator off, wait for the group's end.
4. Rows, names, file index, sums, cuts, position: in batches of 10,000 by the shard's keys. New method `drop_replica`; `drop_closed` is the same for a shard that is gone everywhere, and can become its caller. 5. Files: log, snapshot, fence, intents (`remove_leftovers`). 6. Small bytes that the removed rows named (noted in step 4), if no other row here does. 7. `SeatGone`; when that is committed, the mark goes, last.

- A start finds the mark and goes on. A node that was **off for a week** opens what its old record names, learns from the control plane's log that it is out, and does the same. Until then it answers nothing: the floor is the leader's, and it does not get one past its own position.
- **It may come back, but not before step 7.** `remove_leftovers` says that it is only for ids that nobody uses again, because one that is opened meanwhile would lose its files. That holds here by the record and by the lock. After step 7 the id is used again, as an empty learner. Its lost vote does no harm: it votes again only after it has all that was committed (I-N9 of the join design). That it is not taken for "lost its disk" (`Loss`) has to be tested.
- A crash between `SeatGone` and the last step: the mark is there, and there is nothing behind it. The next start removes it before it opens anything.

**One rule for extra copies under a retention hold (A11).** Three things remove a copy of data that lives on elsewhere: a surplus piece (join design 7.4), the small bytes of a replica that left, and the rows, log and payloads of such a replica (steps 4 to 6). Today the small bytes wait while any hold exists (`SRV/small_reclaim.rs::round`), and steps 4 and 5
would have asked nobody. All three ask **one** function, `extra_copy_may_go(cover, fence)`. What it says is the owner's question (section 14, 3):

| | While a hold exists that may cover it | What follows |
|---|---|---|
| **Strict. This is the design until the owner answers** | none of the three goes. The replica has its mark, answers nothing, and stays "leaving" | moving a seat or a piece gives **no** room. The node is no target for that shard. Retiring a key waits for the files there, and says so. `node add`, `shards moves` and `status` say "waits for retention holds" |
| If the owner says yes | each goes if it is proven that the data is complete without it: 7.3 step 1 for a replica (and small bytes that its rows named are on every member, I-SF5), I-C10 for a piece | as without a hold. Freeing what **nothing** names waits for the hold as today (I-C2b) |

What is the cluster's own (`Cover::Nothing`) goes in both cases. The switch between them is one constant, and a test holds each. Small bytes that **no** row named when the replica went are not an extra copy, but perhaps what a hold keeps: they stay for the hourly round, which waits for the hold as today.

**Found while writing this: a hold can lose the small bytes of a deleted object by moves.** They have no row any more, so a new member never fetches them (step 4 goes by rows). Today every node has them. With three members, each move leaves one copy less, and after three none is left, against I-C2b. So while a hold exists that may cover them, the target of a move also takes from the old member
(if that is dead, from another) the small bytes that no row there names. The list exists (`small_reclaim.rs::first_look`). Belongs to S8, with a scenario.

### 7.4 Who decides, by what

- The leader of the control plane, once a minute, in this order: drains, lost seats, votes on slow disks (ADR-030), then room.
- **Room:** use of the system disk and of the small store, asked of each node (`RoomForAShard` has it). If the fullest node that may have something is 10 points above the emptiest (default), the largest shard of the first that fits twice into the free room of the second, and is not on it, moves. Never a shard that moved
  within a day, splits or merges. Not while a node joins or drains, nor in maintenance. Recorded each time.
- At once: I-SF4's cap, `max(1, nodes / 10)`, for the whole cluster, one for each shard. Base transfers at the rate that devices use (`rebalance_rate_mb_s`).
- New shards: `place_members` takes the three emptiest nodes, with the round robin of I-L12 for the leader (default). Without an answer about room: as now. Never a node that is still leaving this shard.
- By hand: `kiseki-admin shards move <shard> --from <node> --to <node>`, and `shards moves`.

## 8. The bootstrap shard and the cluster's own (question 4)

| What | Decision |
|---|---|
| **Bootstrap shard** | **3 members, like any other** (default). Every node votes in it today (`voter_peers` with none placed), so it grows with the cluster, and it has the objects of the namespace `default`. It is in no map, which the record of section 4 does not need. "Is there a namespace that I do not know?" becomes a question to a member |
| Namespace of the audit segments | an ordinary namespace with one shard: 3 members. Writing and reading go through the gateway, so they ask like everybody. If all three are away, records wait as they do today when that shard has no quorum |
| Control plane, audit log, keys | not shards of this kind. Control plane and audit log stay on every node (the join design limits the votes). That every node has the map, the rights of buckets and the holds is what makes this design small |
| Merged shards, until closed | on their members |

**The cluster's own segments must be right in `ChunkUse` from the first day**: they belong to `OrgId::CLUSTER`, which decides which holds cover them (`Cover`). Lost there, a hold would stop their freeing, and full disks stop the record of operations.

## 9. From stage 1 to stage 2 on a running cluster (question 7)

1. All nodes get the new version. Everything goes on as before: learners are there, each node finds the rows in its own store. The record of members fills itself. An older node stops its control plane at a command that it does not know, so **no new command is sent before every node that is not evicted has answered a
   question that an older one does not know** (`Knows`, which answers with a list of what the node knows; one question for R1, `node add` and the seats; the pattern of ADR-034 §2b).
2. The leader of the control plane then proposes `SeatsOnly`, by itself, once, and on record (default). Conditions: every node answered 1 within a minute; each shard has a leader, three complete members, and a record that fits; no node drains. What is missing is said in `kiseki-admin status`.
   **`min_acks`.** A shard keeps its first number of confirmations for good (`SetMinAcks`). One that was made with `KISEKI_MIN_ACKS=4` cannot do with three members. `LOG/raft_shard_store.rs::shard_min_acks` takes the setting as it is today; **S1 limits it to 3**, so no shard of this release has more. For an older one `SeatsOnly` is refused,
   with the reason: "shard X needs 4 confirmations for each write, and that cannot be changed. This cluster keeps every shard on every node. Make a new cluster and copy the data, or stay as you are." Nothing is half done: the condition is looked at before the entry. I know of no such cluster.
3. From the entry on: no learners by themselves. New shards open on members only. The bootstrap shard goes down to three, one voter at a time, by the removal of step 6 above.
4. Each shard's leader takes its learners out, one after the other. Each such node removes its replica by 7.3, one shard at a time. It asks from the moment of step 2 of 7.3; before that it still answers from its own rows, and both are right.
5. There is no way back after `SeatsOnly`; `upgrades.md` says so. An older node that comes later stops at the entry, and answers nothing.

There is no installation today. Still built this way, because the scenario is cheap and the alternative is "stop the whole cluster".

## 10. Steps

Each can be merged alone. Until S9 a server hosts every shard in production. The harness has a setting that gives what S9 will switch on (`KISEKI_TEST_SEATS_ONLY`, refused in the production profile), so each step has scenarios on nodes that really lack shards.

| Step | What | Right and safe after it, because | Files, about |
|---|---|---|---|
| S0 | Specs: I-L18, I-N11, four amended rows, G80 to G83, index, ADR amendments; the text of the join design's rows with it | words only | 12 |
| S1 | The record of members: commands, field with "leaving", comparison by the leader, `Knows`; `min_acks` at most 3. `shards` shows it. Drain, mover and forced removal need no change, as the leader compares | nothing decides by it yet | 11 |
| R1 | References are given up by the shard (5.7): rows "to give up", `GiveUp`, `TakeMarks`, `GivesUpByItself`, kernel and bridge. Needs nothing of stage 2 | the log decides once; the sender's way ends at a place that all see | 12 + 4 Lean |
| S2 | `ShardReads` in the gateway with this node's store only; `replica_may_answer` with unit and bridges; the gate against reads past it | same answers as before; the places without a floor (3.1, "by id") get one | 16 + 6 Lean |
| S3 | `ShardRows`: look, below, by id, positions, small bytes, place with every row, clock with every answer; the asking side of `ShardReads` | used only where a shard is not hosted: in the harness | 15 |
| S4 | Writes: `PutIntent`, `Outcome`, leases, threshold, maintenance; pins; sums by shard and quotas; the place kept with each part of an open upload (A13) | as S3; sums are right in both stages | 17 |
| S5 | `ChunkUse`, `Moved`, `MayBeDead`; `ReclaimSweep`, devices, payload repair, reseal; kernel and bridge | in stage 1 each node still has all; asking gives the same. **This is the join design's S-a** | 13 + 4 Lean |
| S6 | `LivingIds`; orphans by filter | as S5 | 6 |
| S7 | `StandsOf`; splits, merges, closing, eviction, forced list, room, web, admin tool | as S5 | 18 |
| S8 | `MoveSeat`, `SeatGone`, opening only where named and never past the mark, `seat_may_be_added`; removal of a replica with `replica_may_go` and its bridge; `extra_copy_may_go`; drains by moves; `shards move` | live in the harness only: in stage 1 each node is a learner already | 18 + 5 Lean |
| S9 | `SeatsOnly` by itself; learners go; bootstrap shard to three; `docs/operate/shards.md`, `planning.md`, `upgrades.md`; comments that say "every node" | all of the above runs | 14 |
| S10 | Moves for room, placing by room, votes on slow disks as moves | more moves of a kind that S8 tested | 7 |

**The order of both designs together is `phase-32-order.md`.** Two conditions that were wishes: the join design's J1 **before** S1, and its J7 after S5 **and** with the rule of A7.
**Adversary review before merge:** R1 (counts), S2 and S3 (rows from several instants), S5 (frees), S8 (deletes), S9 (the switch).

**S9 must not be merged before all of S1 to S8 and R1.** S5 is the one that guards live data. A gate in S7 says more than this sentence: no production code outside `LOG` calls `shard_ids()`, but for a list of named places that mean "what is on this node", each with its reason.

## 11. Scenarios and planted bugs

Real servers, mTLS, at least 5 nodes with 3 members, `KISEKI_TEST_SEATS_ONLY` until S9. Each asserts first, by the files on disk, that a node that is asked does **not** have the shard.

1. Objects, small and large, written through each of 5 nodes, read through each of the others at once; list, HEAD, delete, conditional PUT. No 404, no old state. (I-N11, I-V3, I-V5)
2. NFS: create, write, fsync on a node without the shard; read by handle on another without it. Rename, readdir, rmdir. pNFS read through a data server without the shard.
3. A bucket with 4 shards on different members: a list with pages over all; one shard without its quorum: the list says unavailable and is never short.
4. Rights: a directory's list in one shard, the file in another; take the right away; no node shows the file after that was acknowledged. While the shard is split.
5. A split under load: a name that moves is found at each moment, from a node with neither shard.
6. The leader stops, then a second member: reads from a non-member go on with two of three, and are unavailable with one.
7. **Two buckets of one tenant with equal content in shards with different members. Delete one object; after all sweeps the other reads from each node.** (I-C2)
8. Delete an object whose chunks are on nodes without the shard: the space comes back. A sweep with one shard silent frees nothing.
9. An orphan, made by a writer that is killed between chunk and row: gone after its time. No live chunk is ever a candidate that is freed.
10. Move a seat under load, and kill in turn the target, the old node, the shard's leader, the control plane's leader after each step of 7.1. At the end three members, all data, and nothing of the shard on the old node's disk.
11. **Away and back:** a seat leaves node D while the worker there is held after its first batch. Another member loses its disk. D is refused as a target, and the seat goes elsewhere. Then the worker goes on, D says that it is done, and the shard goes back to D. All names read from D. And once more with the record's check taken out, so that only the mark is left. (A1)
12. A node is off while its seat is moved and chunks are deleted; it comes back: it answers nothing old, and its replica goes.
13. Drain of a member in a cluster of 5 with pieces on it: ends, evicted only when nothing names it. Loss of a disk.
14. Quota: a tenant writes through nodes with and without its shards at once and is stopped within the overshoot of today.
15. Retire a system key while replicas are being removed: it ends, and no file under the old key is left.
16. From stage 1 to stage 2 under load, with one node still old at first: nothing is sent; then it is upgraded, and the learners go. No client error but retries. `default` still reads from each node.
17. A caller without the fabric role asks `ShardRows`: refused. A question for another tenant's row: nothing.
18. Disk use of names and small files: on 6 nodes the sum over nodes is 3 times the data, not 6. This is the owner's sentence as a test. (I-L18)
19. Move a seat and a piece while a retention hold exists: nothing of the old copies goes, and the three places that should say so do. Then lift the hold: they go. (A11) A small object is deleted under the hold, then its shard moves three times: its bytes are on three members. (I-C2b)
20. Five nodes become six **without restarting the old ones**; every old object, large and small, reads through the sixth. (A2)
21. A named delete whose answer is lost; 40,000 other changes; the sender comes again. Another object with the same content is still there and reads. The same while the counting shard is merged, and with the leader of the removing shard killed between two batches. (A3)
22. Rights over two shards: remove `d/secret` (shard B), then let Bob into `d/` (shard A), with B's answer to Bob's node held back. Bob never reads it. The same for the removal of a directory. (A4)
23. A node without seats whose clock is ten minutes behind: it writes and reads; its sweep frees nothing that a write on its way names. (A5)
24. Merge L into U, with U's answer before and L's after: nothing is freed, no node is evicted in that pass. (A6)
25. A part of an open upload whose content is stored already, at a moved place, sent through a node without the shard: it is there after its 24 h. (A13)

**Planted bugs, each to be caught:** floor left out at the member (1); the member answers while "leaving" (10, 12); `NotAMember` read as an empty answer (1, 3); one shard of a list left out (3); the check of positions skipped for rows of several nodes (4); "behind" taken as not found at a split (5);
the handler asks on (a loop; 6); `given_up_once` always true (21); a memory of one id in place of the mark (21); marks not taken along in a merge (21); a mark removed when its shard is closed, and the first batch sent again (21); the row "to give up" in another batch than the removal (kill, 21); the sender still gives up after `GivesUpByItself` (21); open in spite of the mark (11); `SeatGone` before the files are gone (11); target not refused (11, with the mark taken out too); `seen` with only the shards that have the names (22); a named position without an answer taken as met (22); `settled_ms` not raised (23); `since` of the asker taken as it is (23); `Moved` not asked (24); a caller that is evicted heard (17); `drop_replica` under a hold (19); a shard that a split made while the sweep asked is left out (7); reclaim by hosted shards only (7); a silent shard counts as "no" (8); tenant left out of `ChunkUse` (holds stop the segments); filter used as a permission (9); a missing filter ignored (9); place not sent because it "is the computed one" (20); old member removed before the new one votes (10);
replica removed while a member is behind (10); position kept while rows go (12); `MembersAre` older than the record taken (10); eviction with a silent shard (13); sums of three members added (14); `SeatsOnly` with an old node (16); no check of the role (17); `True` for each of the five kernels (Lean).

## 12. What the join design asked for

| # | Answer |
|---|---|
| N1, N2 | 7.1 and 7.3 |
| N3 | section 4: the group decides; in the record first when it comes, last when it goes |
| N4 | 7.4, S10. Targets from `ClusterNodes`, "may get something" |
| N5 | 5; a node with no seat has the control plane and asks for the rest |
| N6 | `ChunkUse` (6.1), S5 |
| N7 | the place comes with every row, always (5.2). Who reads goes by it, also for its own rows. `PlacementOverrides` is then only a hint for writes that share content; a wrong hint costs an extra copy, which is surplus, and never a read: a second reference keeps the place of the row that is there (`state_machine.rs`, "Existing row: keep its placement") |
| N8 | 6.4, S8 |
| N9 | section 8: both follow the rule |

A cluster that grew from **two** nodes: its shards have two members, and get a third by the same move without an old node. A cluster of **one** node does not grow (join design, section 3): it has no Raft group for its shards, so there is nothing to add a member to.

## 13. What stays out, and why

- **Speed**: members in the native topology, mirrors of a layout next to the rows, small bytes with the row, reads from followers, a cache of rows on a non-member, a memory "file → shard", asking only the shards of the chunk's tenant before a free. Right first. **Cost that is known:** each look from a node without the shard is one round trip more, a small object two; in a cluster of 10 that is about 7 of 10 requests, in one of 100 it is 97. **What does not hold at 100 nodes is in section 10 of the join design**, for both designs. Nothing was measured; scenario 1 should print it, and a
  run on the perf cluster belongs before the release.
- **Uploads in parts through another node**: GH #716, in work. S4 keeps the place with the part (A13): today `keep_open_uploads` asks `placed_elsewhere`, which knows hosted shards only.
- Merging shards with different members by itself; moving for load and not for room; more than one seat of a shard at once.
- Dead chunk rows seem never to be removed (`state_machine.rs`; one `.remove`, for merges). They grow with every delete, now on 3 nodes and not on N. Not new, and not checked further.
- Slabs never shrink (no caller of `gc_slab` was found). Not new.

## 14. For the owner

1. **Three copies of the names, and no more.** Today names and small files survive as long as one node does, because all have them. Afterwards, if the three nodes of a shard are lost *for good* before one is replaced, the names of that shard are lost, and with them its objects. That is what ADR-026 says, and what
   holds for chunks in three copies. There is no backup yet. Recommended: **yes, three**; the page says how many nodes may be lost.
2. **May shards move by themselves for room** (S10), with a limit and on record, as splits do? Recommended: **yes**. Without it a new node gives no room for names until an admin moves shards by hand.

3. **May an extra copy go while a retention hold exists, if it is proven that the data is complete without it?** One question for surplus pieces, for small files of a replica that left, and for that replica (7.3; the join design's Q1 is the same one). Recommended: **yes**. The hold keeps the data, and it is kept. If not, one tenant's hold makes a new node useless for a full cluster. Until the answer, none goes.

## 15. Not checked

Nothing was run: every "without" in section 3 is from reading. Not read: the FUSE client, `GW/mem_gateway/pieces.rs`, `seal.rs`, `GW/recording.rs`. To be checked when it is built: that `Instant` (`COMP/persistent/storage.rs`) can be met by answers as it is; for R1, that `hydrator.rs::remove_by` is the only place that takes references away (I saw its two callers, and did not follow versions and kept objects to the end); the order of `MembersAre.at` after a forced removal makes a group anew (`forced.rs`); a pin on a member that came later; a node that is cut off during `SeatsOnly`;
whether a removal by drain today keeps the GH #540 bound for the one that left (7, I-L4); whether `Loss` takes a returning empty member for one that lost its disk; that the check of positions is enough
for rows from several nodes, as argued in 5.3 (adversary); sizes of the filters with 4,000,000 rows in a shard; the cost of `StandsOf` counting living rows by node, for which a running count may be needed.

## 16. What the review changed (rev 2)

| | Change | Where |
|---|---|---|
| A1 | a seat stays "leaving" in the record until `SeatGone`; no target until then; not opened while the mark is there; one lock | 4, 7.1, 7.3, 11 |
| A2 | the place goes with every row | 5.2, 12 |
| A3 | step R1: the shard gives up references, by the place in its log; one position remembers all | 5.7, 5.4, G83 |
| A4 | every look has every shard's position; no "file → shard" memory; positions by shared rounds | 5.3 |
| A5 | the member's clock comes with each answer, and counts in `ChunkUse` | 5.2, 6.1 |
| A6 | `Moved` after the last answer, for sweeps and eviction; in the kernel | 6.1, 6.4, 2 |
| A10 | a cluster of one node does not grow | 12 |
| A11 | one rule for extra copies, written for both answers; strict until then | 7.3, 14 |
| A12 | seven named hypotheses; three of the gaps are now arguments of a kernel | 2 |
| A13 | the place is kept with the part | 10 (S4) |
| New | small bytes of deleted objects under a hold go along when a seat moves | 7.3, 7.1 |
| Low | one I-N11; J1 before S1; `min_acks` at most 3, else the switch is refused; evicted callers refused | 1, 5.2, 9, 10 |
| 100 nodes | filters by node, `HasShard` and `Positions` in shared rounds | 4, 5.3, 6.2 |

A7, A8 and A9 are in the join design. None of the thirteen was turned down.
