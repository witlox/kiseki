# Adversary: the join design (J) and the stage 2 design (S)

Read at origin/main `d0413ac51`. Everything is from reading. Nothing was built, run or tested.
"Seen" means that the code or the text says it. "Inferred" means that I put the sequence together from it.

## Critical

### A1. The worker that removes the old replica deletes the new one (S 7.1 step 2, 7.3)

Sequence (inferred):
1. Shard S moves from D to E. D has the mark "leaving" and deletes rows in batches.
2. Another member of S loses its disk, or its node drains. D is not on S any more, so it is a valid target: `MoveSeat { S, to: D }`.
3. D "opens the shard, empty, when it applies 1". The worker checked "no move brings the shard here" once, at its step 1, and goes on.
4. The base arrives. The worker deletes by the keys of S, so it takes rows of the new base, and then files of the new log. The mark goes last, so `whole` is true again.
5. D's position is high. It votes, the other old member leaves.

Result: one of three "complete" members lacks names. It meets the floor and says "not found" for an acknowledged object. It also counts as a complete copy when the next one is removed.
Evidence: `leftovers.rs::remove_leftovers` says "Only for one whose id nobody uses again ... one that is opened meanwhile would lose its files". S 7.3 says that the shard may come back and names `Loss` as the thing to test, not this.
Fix: D does not open S while the mark is there. The opener and the worker share one lock for each shard. The control plane refuses a target that still has something of the shard. The mark carries the number of the move that ended the seat.
Planted bug: open in spite of the mark. Scenario: move away and back while the removal is held after its first batch.

## High

### A2. "At the computed place" means another place on another node (J 7.1 with S 5.2, S 12 N7)

J 7.1: the base of `PlacementOverrides` "stays until the process ends". S 5.2: the member sends "places of the chunks that are not at the computed place".
Sequence (inferred):
1. Five nodes. Chunks have three copies at the place computed from {1..5}.
2. Node 6 joins. Nobody restarts the old nodes (J 3, step 5). Node 6 computes from its own list: six nodes, EC 4+2.
3. A client reads an old object through node 6. Member 2 finds the chunk at *its* computed place and sends no place.
4. Node 6 computes six holders and looks for fragments. None exists in that form.

Result: each old object is unreadable through the new node. From 6 to 9 nodes, a chunk misses 3 or more of its 6 fragments at the place that the new node computes in about 24 % of cases (20 of 84), which EC 4+2 cannot read.
Evidence: `runtime.rs` builds `computed` from `cfg.raft_peers` and `defaults_for(cluster_size)`. `chunk-cluster/lib.rs::read_chunk` tries the places that it knows and the computed one, and has no search beyond that.
Fix: the answer always has the place from the row, never "as computed". Scenario 4 of J finds it only if it reads through the new node without restarting any.

### A3. References given up twice, if the memory of what was told forgets (S 5.4)

S: "An answer about a change that it was told of before adds nothing." It gives no lifetime for that memory. Today's memory is bounded: 32,768 outcomes, 2^18 chunks (`hydration_signal.rs`).
Sequence (inferred):
1. A named delete is appended, the answer gets lost. `release_late` goes on for up to 600 s.
2. The repeat with the same id succeeds. `Outcome` tells the references, the sender gives them up.
3. 32,768 other changes go by. The id is forgotten.
4. `release_late` asks `Outcome`, is told again, and gives them up again.

Result: a chunk that another object uses goes from 2 to 0, gets a tombstone and is freed after the grace period. Acknowledged data is lost.
Evidence: today the one store hands them out once (`take_removed`). `decrement_chunk_refcount` has no id of the change, so the log cannot tell a second one.
S 11 has "given up twice" as a planted bug, but a test with two sends close together passes with a bounded memory.
Fix: the mark "told" lives as long as any send of that change, by a guard like `KeptOutcome`. Better: the decrement carries the id of the change and the log takes it once.
Planted bug: a memory of size 1.

### A4. Rights over several shards: shards that were not asked have no position (S 5.3)

Today `seen` has every shard of the namespace, from one instant. `changes.rs::positions` records nothing if it has fewer than two positions.
Sequence (inferred; needs a bucket with directories and more than one shard):
1. `d/` is in shard A, `d/secret` in shard B.
2. An admin removes `d/secret` (B:20), then lets Bob into `d/` (A:11). The look for the second change asked only A, so the change does not say B:20.
3. Bob's look gets B's answer from before 20 and A's from after 11. No row names a position that is missing.

Result: Bob reads a file that was removed before Bob was let in. The same hole is open for the removal of a directory.
S also does not say what happens when a row names a position of a shard that was not asked. The "file to shard" memory makes that the usual case for handles.
Fix: each look gets at least the position of every shard of the namespace. "Fewer than two" is decided by the map and not by the answers. A named position without an answer counts as "behind".
Planted bug: `seen` with only the shards that have the names.

### A5. The clock of a node without seats (S 5.4, 6.1; ADR-047 R3-4)

`settled_ms` follows the floors of *hosted* shards (`raft_shard_store.rs::FloorRounds::prune`). `mem_gateway.rs` uses max(wall clock, `settled_ms`) for the sequence of a write, `reclaim.rs` for the moment of a look. S does not mention it.
Sequences (inferred):
- (a) A node without seats has a clock that is behind by more than the floor's lag. Each PUT gets a sequence below the floor and is refused, for as long as the clock is wrong.
- (b) Its clock is behind by more than the grace period. It sends `ChunkUse { since }` from the past. "No write from before `since` can still come" is true too early. It frees a chunk that a write names which is still on its way. The name then leads to lost bytes.

Fix: each answer has the member's floor plus lag, and the asker merges it into `settled_ms`. In `ChunkUse` the member uses max(`since`, its own). Scenario: a node without seats whose clock is ten minutes behind.

## Medium

### A6. A merge between two answers hides rows (S 6.1, 6.4)
U is asked first and has no rows of L yet. The merge L into U starts and ends. L is asked then and has no rows any more. U is in the list, so the rule "those that are not in the list are asked too" does not ask it again.
Eviction decides from a single look, so X goes although rows of L still place pieces on it. Each such chunk has one piece less than its row says. For frees it takes the same miss at two looks, since `reclaim.rs` unmarks at each; unlikely. The window is narrow, as a whole merge has to fit between two answers.
Evidence: `drain_driver.rs::chunk_rows_by_shard` guards against exactly this today. It reads `gone_to` before and after.
Fix: a receiver that an answer names is asked *after* that answer, in the list or not. Eviction uses two looks, or the same guard.

### A7. A piece is moved to where a sweep is freeing it (J 7.4)
Node T has an old surplus piece. The mover copies to T, which renews it, then proposes `RelocateChunkFragment`. The shard has no quorum for longer than the grace period. The quorum returns; T's second question is answered just before the change commits. T frees, then the row places a piece on T.
`all_decided` covers sequences of writes, and this change has none. One piece is missing until scrub repairs it.
Fix: if more than `ASK_AGAIN_AFTER` went by, the mover checks the target again after the commit and copies again. Or: no surplus free while a move of that chunk is under way.

### A8. A cancelled join comes back (J 5, 8)
`tend.rs::Seats` keeps each voter that the group ever had and adds those that are missing, except those in `Left`. `Left` has evicted nodes only. Node 7 got its vote in one group, then `node add cancel 7`. The next tick adds 7 again. If 7 is dead, the control plane stays with a dead voter.
Fix: a cancelled number goes into `Left`, in both groups, on every node. Scenario 6 has to wait for several ticks after the cancel, and change the leader.

### A9. Adding while a voter is away cannot be cancelled (J 3, 5, scenario 5)
Three nodes, 3 is dead. Node 4 gets its vote: three of 1, 2, 3, 4 are needed. Node 4 dies while `Joining`. Two of four are alive: no majority in the control plane or the audit log. Cancel, drain and forced removal all need one. Before the join, 1 and 2 went on alone.
"Not worse, not better" holds for four living voters only. It is the case that J 3 wants to help.
Fix: with a voter away, node 4 stays a learner until the dead one goes, and both change in one step. Or say it in the answer, want `--yes`, and describe the way out.

### A10. A cluster of one node cannot grow as described (J 3; S 12, last line)
S says that a cluster "that grew from one" gets its seats by the same move. With one peer `runs_multi_node_raft` is false, and the log is a `PersistentShardStore`. I saw no Raft group for its shards, so there is nothing to add a member to. J neither refuses it nor mentions it.
The audit group and the key members were not checked for one node.
Fix: `node add` refuses there and says so, and the last line of S 12 changes.

### A11. Retention holds hit stage 2 as well, and only J asks (J 14 Q1; S 7.3)
`small_reclaim.rs::round` returns at once while any hold exists. So after a move the small files of the shard stay on the old node: no room is won, and the retirement of a key does not end while the hold lasts. S says of this round "its rule is right as it is".
Step 4 and 5 of 7.3 delete the log and its payloads with no fence at all. So the two parts of one removal follow different rules.
Fix: one question to the owner for all three: surplus pieces, small bytes of a replica that left, and `drop_replica`.

### A12. Proofs that a wrong implementation passes
- `all_answered_and_none_names` counts answers. In A6 it is true and the answer is wrong. `SweepAsksEveryShard` speaks of the rows of all shards at *one* step `t`; answers from several instants do not give that. New premise: no row changed its shard between the answers.
- `SweepAsksEveryShard` also needs the *list* of shards to be complete at a confirmed tip. That is no input of the predicate.
- `replica_may_answer(whole, ..)` takes `whole` as given. In A1 it is true and the replica is not whole.
- `replica_may_go(is_named, ..)`: nothing ties `is_named` to a tip after the last move.
- `hintent` of `bridge_I_C2_kernel` ("no write on its way names it") rests on the grace period and on clocks. Stage 2 moves it to another node's clock (A5). S does not list it among the premises that change.
- `GcByKernel` takes "count is positive while referenced" as given. Both designs say so. It also speaks of the whole chunk as `durable`, so it says nothing of one piece; `bridge_I_C2_surplus` needs its own statement with pieces.
Fix: write each as a hypothesis with a name, and give each a row of evidence and a planted bug.

### A13. Places of parts of an open upload (S 3, 5)
`mem_gateway.rs::keep_open_uploads` asks `placed_elsewhere`, whose index is fed by hosted shards only. For a part whose content is stored already, at a moved place, a node without the shard renews at the wrong nodes. After 24 h such a part can go as an orphan. The completion checks the parts and tells the client to send them again, so nothing is lost in silence.
Fix: keep the place with the part.

## Low, and contradictions

- **I-N11 has two texts.** S says that its text replaces J's. J should not have one at all. J's text names I-V3 and I-CS2, but not I-V5.
- **Order.** J says "J1 before stage 2 if possible", S says "before S1". Make it a condition. J7 needs S5 *and* the rule of A7.
- **I-L18 against `KISEKI_MIN_ACKS`.** A shard keeps its first `min_acks` for good (`SetMinAcks`, `get_or_insert`). If that is 4 on seven nodes, the bootstrap shard cannot go to three. S 9 has no step for it. With the default of 2 it works.
- **`Below` opens names at the member** for any fabric certificate. That is no new power today, as the same certificate gets each tenant's keys (`tenant_grpc.rs::require_fabric`). An evicted node with a certificate that is not revoked can ask `ShardRows`. Refuse callers in the evicted set; it is one check.

## Simpler

1. Always send the place with the row (closes A2, drops the meaning of "computed" between nodes).
2. Put the id of the change into the decrement (closes A3). Then it no longer matters who asks `Outcome`, or how often.
3. Do not take a node as a target for a shard that it is still leaving (closes A1 without a lock protocol, if the record keeps the seat as "leaving" until the node says that it is done).
4. Ask each shard of a namespace on each look at first. Add the "file to shard" memory later, after measuring.

## Tried, and could not break

- **An acknowledgement by a member that left.** Each `PutAnswer` has `held`, `fenced` and `voters`, the newest change of members. An old list cannot count an answer.
- **The filter for orphans.** It only makes candidates. They wait 24 h and go through the full question. A false hit only delays.
- **Rights with positions, when all shards are asked.** Rights before the write and the write before the rights are both caught. So is a split between two answers.
- **The bootstrap shard from N to three members** with the default `min_acks`.
- **An upload part that equals a live, moved chunk.** The completion asks again.
- **Two nodes that free surplus pieces at once**, for a row that does not change.
- **A node that was off for a week.** Its log is behind, so it is not elected, and it gets no floor past its position.
- **A stolen node certificate**: gets nothing through `ShardRows` that it cannot get today. That is a statement about today's hole, not a good state.
- **One tenant's rows for another**: checked by the member and by the asker. I found no path around both, in the text.

## Not checked

- `forced.rs`: making a group again, against the order of `MembersAre.at`.
- Fences and `Loss` for a node that comes back as an empty member. S names it as open.
- Leases, NFS state, pNFS recalls and quotas across nodes, beyond reading `quota_counts.rs`.
- Pins on a member that got its base later.
- A node that is cut off during `SeatsOnly`, and a crash in the middle of it. I read S 9 and found nothing, but did not read the code that it copies (ADR-034 §2b).
- HIPAA references that are kept (I-C2b), when their shard moves.
- The segments of the audit log in `ChunkUse` (`Cover`).
- The Lean proofs, except `BridgeReclaimFenceKernel.lean` and the part of `BridgeLogShardKernel.lean` on I-C2.
- ADR texts, except ADR-047 and by search.
- FUSE client, `pieces.rs`, `seal.rs`.
