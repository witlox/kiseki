# The order of all steps: a node is added, and a shard lives on its members only

Architect, 2027-01-02. One list for `phase-32-adding-a-node.md` (J, rev 2) and `phase-32-three-nodes-per-shard.md` (S, rev 2). "Sc" are scenarios: J1.. and S1.. by the numbers in the two designs (J section 12, S section 11), on real
servers with mTLS. "Bug" is what is planted and has to be caught. Kernels have their unit, bridge and caller in the same step. Nothing here was built.

**Rules for the order**
- Each step can be merged alone, and the product is right after it. `node add` and moving seats are refused in production until step 24, and say so.
- No server gives up a learner before 18. Nothing deletes a replica before 17, or a surplus piece before 22.
- A step may begin before the one above it is merged, if its column "before it" allows that. It is merged in this order.
- Every step runs `make`, and `make verify-lean` if it has Lean; `lemma-obligations` afterwards.

| # | Step | Must be there | Proven functions | Scenarios and planted bugs | Review before merge |
|---|---|---|---|---|---|
| 1 | **J0** Lean: the size of a group changes (G78). | – | – (theorem, `stepGrowth_keeps_majority`) | Lean: with the majority of the start in place of the step's, the theorem fails | adversary on the statements |
| 2 | **J1** `ClusterNodes`, one live source. | – | – | a test for each group of readers. Bug: `set_shard_voters` drops a node that it does not know | usual |
| V1 | **Never a fifth voter** (escalation 2027-01-02, High): a learner is promoted only while the shard has at most RF voters; the planner removes a draining voter before it promotes again | 2 (the same files) | `voter_removal_keeps_floor` (is there; its input is the voters that are left) | two drains in one shard: never more than four voters, and every acknowledged write is read back. Bugs: the limit left out; the limit in the planner only, so that the mover passes it; the floor counted without the draining voters | **adversary** (durability) |
| 3 | **D0** (= S0) Specs in one go: I-N8 to I-N11, I-C10, I-L18, amended rows, G77, G79 to G83, index 232 → 238, ADR amendments | both designs accepted; 1 for G78's text | – | gates: `lemma-index`, `theorem-sync`, `adr-mirror` | analyst |
| 4 | **R1** References are given up by the shard (A3) | 3; the switch needs `Knows`, which it brings | `given_up_once` | S21, S7. Bugs: always true; a memory of one id; marks left behind in a merge; row "to give up" in another batch; the sender goes on after the switch | **adversary** (counts) |
| 5 | **J2** The list of nodes, its commands, refusals, `Left` with cancelled numbers; a cluster of one is refused (A10) | 2, 3; `Knows` from 4 | – | J8, J9, J15. Bugs: evicted number admitted; record after the act; list from the setting | usual |
| 6 | **J10a** Certificates bind to the list | 5 | `fabric_binding_admitted` (is there; other input) | J13, first half. Bugs: still binds to voters; an evicted node is bound | **adversary** (whom an audit record is believed from) |
| 7 | **J3** Votes in control plane and audit log: join, take over a seat, cancel (A8, A9) | 1, 5 | `change_keeps_quorum`, `learner_holds_all` | J5, J6. Bugs: kernel `true`; asked only with the new node, for a promotion or for a seat that is taken over; a complete voter that goes is counted; add and remove in two changes; promote before caught up; cancelled number not in `Left` | **adversary** (quorums) |
| 8 | **J10b** At most 7 votes, odd; founding with more; audit log on its voters only | 6, 7 | as 7 | J13. Bugs: eighth vote; a read of the audit log from a node without it says "nothing" | usual |
| 9 | **J10c** Holds with nodes away: the fence has a time | 3 | `reclaim_permitted` (is there; `behind` is wider) | J14. Bugs: wait for voters only, without the time; time counted from the end of the confirmation | **adversary** (I-C2b) |
| 10 | **S1** The record of members with "leaving"; `min_acks` at most 3 | **2 (a condition)**, 3, `Knows` | – | record after a drain, a crash, a change of leader. Bug: an older `MembersAre` taken | usual |
| 11 | **S2** `ShardReads` with the own store; the floor everywhere | 3 | `replica_may_answer` (five arguments) | S1 on one node's store; "by id" without a floor. Bug: floor left out; gate against reads past it | **adversary** |
| 12 | **S3** `ShardRows`: look, below, by id, positions, small bytes; place and clock with each answer (A2, A4, A5) | 10, 11, 6 (who may ask) | as 11, at the member | S1 to S6, S17, S20, S22, S23. Bugs: `NotAMember` as empty; one shard left out; `seen` with only some shards; a position without an answer taken as met; place not sent; clock not raised; evicted caller heard; handler asks on | **adversary** |
| F1 | **Files in pieces** (GH #725, owner 2027-01-02): a file written front to back over NFS or a mount is stored in pieces while it is written; no limit of 4 GiB, and memory that does not grow with the file | GH #716 merged; its own spec and design first (not written yet) | to be said by its design | a file of more than 4 GiB over NFSv4, NFSv3 and the mount, read back the same; the node stopped, the disk full and the quota used up in the middle; two writers. Bugs: by its design | **adversary** (written data) |
| 13 | **S4** Writes, outcome, leases, pins, sums, places of upload parts (A13) | 4, 12; GH #716 merged | – | S1, S2, S14, S25. Bugs: sums of three members added; place not kept with the part | usual |
| 14 | **S5** "Is this chunk used?" asked of every shard: reclaim, devices, repair, reseal (A6) | 12 | `all_answered_and_none_names` (with `moved` and the age of the answer) | S7, S8, S24, S23. Bugs: hosted shards only; a silent shard is "no"; `Moved` not asked; `since` of the asker; tenant left out; no limit of age; list of shards from before the mark | **adversary** (frees). The most dangerous one |
| 15 | **S6** Orphans by filter, one for each node | 14 | as 14 | S9. Bugs: a filter as permission; a missing filter ignored | with 14's reviewer |
| 16 | **S7** Deciders ask: splits, merges, closing, eviction, forced list, room, web, admin tool; the gate on `shard_ids()` | 14 | as 14, for eviction | S13, S24, S5. Bugs: eviction with a silent shard; merge of shards with different members | usual |
| 17 | **S8** Moving a seat; removing a replica; drains by moves (A1, A11) | 4, 10, 13 to 16 | `seat_may_be_added`, `replica_may_go` | S10, S11, S12, S13, S15, S19. Bugs: opened in spite of the mark; `SeatGone` before the files are gone; target not refused; old one out before the new one votes; removed while a member is behind; small bytes under a hold not taken along; a replica goes under a hold while a member lacks small bytes | **adversary** (deletes) |
| 18 | **S9** `SeatsOnly`: the switch; the bootstrap shard to three | **all of 4 and 10 to 17** | – | S16, S18, and S1 to S25 without the test setting. Bugs: switch with an old node; switch with a shard that needs 4 confirmations | **adversary** |
| 19 | **J4** `Joining` → `Active`, closed ports, cancel, `nodes` | 6 to 8, 18 | `joining_node_may_activate` | J1, J6, J7, J10. Bugs: placement before Active; joining node counts for a drain; "every node" without the joining one; "not found" from a node without a seat | usual |
| 20 | **J5** New chunks go to Active nodes; 5 to 6; the index is a bounded hint | 12 (place with the row), 19 | – | J4, S20. Bug: a read goes by the computed place | usual |
| 21 | **J6** Planner for pieces, rate, progress; the target is renewed after the change (A7) | 19, 20 | – | J2 without freeing, J12. Bugs: row changed before the copy is checked; target not renewed | usual |
| 22 | **J7** `SurplusSweep` | **14 and 21 (conditions)**, 17 for `extra_copy_may_go`, 9 | `surplus_piece_may_go` | J2, J11, J12, S19. Bugs: frees on "no row found"; one shard's word; does not look at the other pieces; no grace period; under a hold, frees what no row names | **adversary** (frees) |
| 23 | **S10** (= J8) Seats move for room, and to a new node | 17, 19 | as 17 | J3; fullest to emptiest and then it stops. Bugs: a node that is still leaving as a target; moves back and forth | usual |
| 24 | **J9** Allowed in production; `nodes.md`, `planning.md`, `upgrades.md`, `shards.md` | all | – | all of J on the production profile, J16 with figures; the perf cluster, if the owner wants it | adversary on the whole, integrator |
| later | **J11** Raft callers bound to the list | 6 | | | adversary |

**F1 is not one of the 24 and changes none of them.** It is in the gateway's buffers for NFS and the mount, so it can be built beside 5 to 12. Architect default, until its design says otherwise: it is merged before 13, so that 13 keeps the place of its pieces as it does for the parts of an upload.

**What can be done at the same time:** 4 beside 5 to 9 (4 is in the log and the hydrator, they are in the control plane), but `Knows` comes with whichever is first. 9 beside 7 and 8. 11 beside 10. 15 and 16 after 14, beside 13.

**The owner has decided (2027-01-02):** an extra copy may go under a retention hold if the data is proven complete without it; three copies of names and no more; shards may move by themselves for room. So 17 and 22 build one rule and no strict variant.

**Where it could stop and still be right:** after 9 (a cluster with more than 7 nodes and with holds is better off, nothing else changed), and after 18 (stage 2 without growth). Not between 19 and 24: a node that joins and gives no room is what the join design advises against.

**Hypotheses and their steps** (each: named in its bridge, a row in `enforcement-map.md`, its bug above): `JointConsensus` 1, `CompleteIsMeasured` 7, `RowsCount` 4, `HoldsReachAll` 9, `MovesAreCounted`, `ListIsWhole`, `OlderWritesDecided`, `AnswersAreFresh` 14, `SaidAtTheTip`, `MarkCoversTheDisk` 17, `PiecesNeeded` 22, `TargetKept` 21.
