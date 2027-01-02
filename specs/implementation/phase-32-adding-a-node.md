# Design, rev 2: a node is added to a running production cluster

Architect, 2027-01-02, rev 2 after the review `phase-32-review.md` (A1 to A13; what it changed is in section 15). The order of all steps is
`phase-32-order.md`. Proposed text for an **amendment to ADR-035**. Read at `1a627c80d`; nothing was built, proven or
run. "Default" marks an architect default. "Stage 2" is the other design (`phase-32-three-nodes-per-shard.md`, rev 2): a shard lives on its three members only, and every other node asks a member.

## 0. In short

1. Specs and proofs come first: five new invariants (section 1), and one real gap in the theorem: the size of a Raft
   group is a constant in the model, so **no proof covers a control plane that grows from 3 to 4** (section 2).
2. The cluster keeps its own list of nodes, in the control plane's log. An admin adds to it with one recorded command.
   `KISEKI_RAFT_PEERS` is how a node finds the cluster at first, and no longer says who belongs to it.
3. A new node first gets everything that the control plane has, as a learner. Then it serves clients by asking members (stage 2), and only then gets pieces of
   files and seats in shards. **It does not have to vote for any of that.** At most seven nodes vote (step J10, which is in this release).
4. It gives room in two ways: pieces move to it, and it becomes a member of some shards. Both help only if the old node
   then **frees** what moved. Neither freeing exists today.
5. The sweeps that free chunks go by the shards that a node hosts. **After stage 2 they would free live data**, and the
   proofs would stay green (section 7.4). This is the most dangerous point of both designs together.

### Who decides what already (no rival ADR)

| ADR | Decides | This amendment |
|---|---|---|
| 035 | node states, drain; "(new) -> Active" without a how | amended |
| 026 | 3 of N members, constant groups per node | nothing new; stage 2 builds it |
| 005 | a chunk keeps its form and its place | one new sentence: a piece may move for balance |
| 025 | admin calls; a node's certificate binds to one **voter** (D32a) | `NodeAdd`, `NodeAddCancel`; the binding changes in step J10a |
| 051 | retention holds; "acknowledged once every voter has it" | extra copies, if the owner agrees (Q1); a hold is acknowledged with nodes away (J10c) |
| 003 Rev 3 | retirement asks every node that any node names | finds the new node by the list |
| 009, 041, 047, 049 | audit group, transport, intents, inventory | unchanged |

## 1. The invariants

Text for `specs/invariants.md`. Status of each: "Proposed (2027-01-02, G77 to G79)".

> **I-N8** The nodes of a cluster are a list in the control plane's log (I-L15). The list changes by one node at a time, and
> only by a recorded act of a cluster admin (I-A7, I-N6). A number that was ever in it is never given to another node.
> Whoever needs the answer of *every* node takes the list at a confirmed tip, and a node that is joining is in it.
>
> **I-N9** A node gets a vote in a Raft group only when it holds everything that the group had committed when it was asked,
> and when the voters that are known to hold that are, with it, a majority of the voters there will be. This holds for the
> control plane, the audit log and each shard. A vote is taken from a node only if the same is true of those that stay.
>
> **I-N10** A joining node becomes `Active` only when it holds what the control plane had committed when it was asked, reaches the audit log's leader,
> has the keys, and it and every node that answers reach each other. Before that no chunk is placed on it, no shard has it as a member, and it
> does not count among the nodes that stay when another one drains (I-N4). Whether it votes makes no difference.
>
> **I-C10** A node frees its piece of a chunk that is still used only if each shard that can have a row for the chunk has said, at a
> confirmed tip, that no live row places a piece here, if every piece that such a row does place was seen where it is, and
> if nothing relies on this one any more (the grace period of I-C2). A shard that does not answer, or a row that is not found,
> never permits it.

**I-N11** (what a node says about a shard that it does not have) has one text, in the stage 2 design, section 1.
(`I-C9` stays unused: it was once cited and never existed.)

**Amended.** I-N1: "`(new)` -> `Active` is the operator's `node add` (I-N8 to I-N10)". I-N4: the nodes that count are `Active`.
I-SF4: a seat may also move for room. I-C2b: "Freeing a surplus piece (I-C10) is no GC of the chunk" (only if Q1 is yes), and "A node
frees nothing that a hold may cover unless it confirmed the control plane's log a short time ago, and a hold is acknowledged when every node has it or can free nothing any more" (J10c).

**Roles in the lemma index** (`theorem.md` §5). None becomes a new safety lemma: the clauses' proofs take the lemmas on the
right already, and a new hypothesis that no proof uses is rejected by the build.

| ID | Role | Why: what fails without it |
|---|---|---|
| I-N8 | ρ→I-K6 | retirement asks every node; one that is not in the list still has data under the epoch that is destroyed |
| I-N9 | ρ→I-L15 | the control plane's log is on fewer than a majority. The same rule gives I-A1 (audit) and I-N3 (shards) |
| I-N10 | ρ→I-L5 | a piece counts as stored on a node that others do not reach |
| I-N11 | ρ→I-V3 | in the stage 2 design |
| I-C10 | ρ→I-C2 | a used chunk loses the pieces that it needs |

Index, with stage 2: 232 now + 5 in ρ + I-L18 in Π = **238**. `lemma-index.py` checks the counts. I-N1 and I-SF4 stay Π. The evidence rows of I-L15, I-A1,
I-N3, I-C2 and I-L5 in `enforcement-map.md` must name the new paths, or their ENFORCED no longer says what runs.

**No acknowledged write is lost or hidden while it grows**, clause by clause:

| Clause | Lemma at risk | Held by |
|---|---|---|
| T | I-L17, I-X3 | a join changes no shard; a new member starts from the shard base (ADR-040 §D6.2) |
| O | I-L1, I-L15 | I-N9 |
| D | I-L2, I-L5, I-N3, I-K6 | I-N8, I-N9, I-N10; copy, check, change the row, and only **then** free |
| R | I-V3, I-CS2 | I-N11 |
| I | I-C2, I-C2b, I-L4 | I-C10 |
| N | I-T1, I-K family | no key moves; no tenant right changes |
| A | I-A1, I-A7, I-N6 | I-N9; recorded before it is done |

**Findings** for `theorem-gaps.md`:
- **G77** Nothing says who is in a cluster, and `(new) -> Active` has no condition. Each node goes by its own environment. → I-N8, I-N10, I-N11.
- **G78** The theorem's group size never changes, so the growth of a group is outside it. → section 2, I-N9.
- **G79** Nothing says when a piece that no row places here may go, and I-C2b can be read to forbid it. → I-C10.

## 2. The proofs

### What decides today

| Kernel | Decides now | For the join |
|---|---|---|
| `can_promote_caught_up_learner` | promotion in shards: `drain_driver.rs::plan`, `by_itself/moves.rs` | seats in shards. **Not** the control plane or audit log: `kiseki-raft/src/tend.rs` compares the two positions itself, by no kernel |
| `voter_removal_keeps_floor` | removal from a shard: `drain_driver.rs::plan` | the old member goes when a seat moves. Says nothing of a group that grows |
| `can_drain_node` | `storage_admin/drains.rs::begin_drain` | unchanged, fed with Active nodes |
| `node_state_transition_valid` | only `kiseki-control/src/node_lifecycle.rs` | unchanged codes. Joining is a stage before the states |
| `fabric_binding_admitted` | whose certificate a caller has | fed with the list instead of the voters in J10 |
| `reclaim_permitted`, `can_gc_chunk_with_hold` | freeing | the first stays; surplus needs a new one |

`BridgeNodeDrainKernel::bridge_I_N3` and `TopologyDrainAndMerge::stepMigration_preserves_rf_floor` cover "one in, one out" in
a shard, whose size stays 3. That is all of section 6, and they need no change for it. They do **not** cover the control plane and the audit log, which grow.

### G78: the gap

`TheoremModel.lean`: `Cfg.rf : Group → Nat` is fixed for a whole execution, `maj g = rf g / 2 + 1`, and F2 lets a group lose copies down to
that. With rf 3 the model is content with 2 copies. Four voters need 3. So the theorem as it stands says too little about a grown control plane.

**Fix:** `Cfg.rf` and `Cfg.maj` take the time as well (`rf : Nat → Group → Nat`). The lemmas that read `maj` (I-L15, I-K21, I-N3, I-L4, I-A1) take the `maj` of the
step that they speak of. Then the step at which rf grows from 3 to 4 demands 3 copies **at that step**, which is what I-N9 promises. 48 lines
in 16 files use `rf` or `maj`; for a constant rf each proof has to go through as before. The reference execution gets one growing step, so that it is not empty.

`theorem.md`: F2 says "of the voters at that time, and of both sets while a change is under way". §8 "Assumed" gets: "openraft changes voters as Raft's joint
consensus does". Today nothing there says so, and the drain relies on it already.

### New proven functions, each with its caller in production

| Function | True if | Called by |
|---|---|---|
| `change_keeps_quorum(complete_after, voters_after)`, new `kiseki-raft/src/join_kernel.rs` | `2 * complete_after > voters_after` | `tend.rs::next`, for each promotion and removal. **Called twice for a promotion and for a seat that is taken over**: with the new node counted (I-N9) and without it (F2 allows its loss right after the change; A9, section 5). The caller counts the complete voters by node, over the new set: one that is complete and goes does not count |
| `learner_holds_all(matched, committed)`, same file | `matched >= committed` | `tend.rs::look`. `kiseki-raft` does not depend on `kiseki-control`, where its twin is |
| `joining_node_may_activate(holds_control, reaches_audit, has_keys, unreached)`, `node_drain_kernel.rs` | all three, and `unreached == 0` | the leader, before `ActivateNode` |
| `surplus_piece_may_go(rows_here, shards_silent, moved, live_rows, pieces_unseen, relied_on)`, `reclaim_fence_kernel.rs` | `rows_here == 0`, `shards_silent == 0`, `moved == 0`, `live_rows > 0`, `pieces_unseen == 0`, not `relied_on` | `SurplusSweep`, for each piece |

I-N8 gets no kernel: it is "the list comes from the log". It needs scenarios. `joining_node_may_activate` is a plain
"and", so its proof is worth little; the scenarios carry I-N10. `validate_membership_change` (`kiseki-raft/src/membership.rs`) has no caller outside its tests: delete it.

**Taken as given (A12), each with an evidence row and a planted bug:**

| Hypothesis | Says | Could a better kernel close it? |
|---|---|---|
| `JointConsensus` | openraft changes voters as Raft's joint consensus does; a change of two nodes at once needs both majorities | no, `theorem.md` §8 |
| `CompleteIsMeasured` | who counts as complete answered in this look and has `matched >= committed` | the comparison is `learner_holds_all`; that `matched` is right is openraft's |
| `PiecesNeeded` | a chunk has a number of pieces and needs some; `pieces_unseen` was counted by looking at each place that a live row names | it is the statement of `bridge_I_C2_surplus` itself, with pieces. `GcByKernel` cannot carry it |
| `AnswersAreFresh`, `MovesAreCounted` | as in the stage 2 design, section 2 | there |
| `TargetKept` | after the row was changed, the mover renewed the piece at its target, or copied it again (7.4) | no: it is about the order of two nodes |
| `HoldsReachAll` | while a node's confirmation is valid, it has every hold that was acknowledged (J10c) | the comparison of times yes; that steady clocks run alike within a few percent stays |

### Lean files that change

| File | Change |
|---|---|
| `theorem/TheoremModel.lean`, `TheoremLemmas.lean`, `TheoremClauses.lean`, `TheoremFailure.lean`, `TheoremInvariant.lean`, `TheoremPreservation.lean`, `TheoremProgress.lean`, `TheoremReference.lean`, `TheoremWitness.lean` | rf with time (G78) |
| bridges that use rf or maj: `BridgeNodeDrainKernel`, `BridgeTopologyDrainAndMerge`, `BridgeDecoupledAckRaft`, `BridgeLogShardKernel`, `BridgeChunkRefcountConvergence`, `BridgeNativeGatewaySemantics`, `BridgeSlabCompactorTiering` | the same, mostly by hand-through |
| `protocols/TopologyDrainAndMerge.lean` | new `GrowthState` with the steps add, catch up, promote, cancel; theorem `stepGrowth_keeps_majority` |
| `theorem/BridgeTopologyDrainAndMerge.lean` | growth → I-L15 (its second line) and I-A1 (its second line) |
| new `inplace_voter_join_kernel/Spec.lean`, `Proof.lean`; new `theorem/BridgeVoterJoinKernel.lean` | `bridge_I_L15_growth`, `bridge_I_A1_growth`: with `True` for the kernel the proofs must fail |
| `inplace_reclaim_fence_kernel/Spec.lean`, `Proof.lean`; `theorem/BridgeReclaimFenceKernel.lean` | `bridge_I_C2_surplus`: a chunk has a number of pieces and needs some; a surplus one goes only if those needed are left |
| `inplace_node_drain_kernel/Spec.lean`, `Proof.lean` | `joining_node_may_activate` |
| `theorem/TheoremAll.lean`, `verify.sh` (`REPLAY_DECLS`), `batch.json`, receipts, `verification/README.md` | the new entries |

## 3. What the operator does

1. Issue a certificate for the new host (`spiffe://cluster/fabric/<fqdn>`). Let it reach the keyservers.
2. Start the node with empty disks, a number never used before, `KISEKI_BOOTSTRAP=false`, and `KISEKI_RAFT_PEERS` = some or all present nodes plus
   itself. It says "node 7 waits: it is not a member yet. Run `kiseki-admin node add 7 ...`". It serves nothing.
3. `kiseki-admin node add 7 --raft node7.example.com:9300 [--data ...] [--mgmt ...] [--s3 ...] [--ds ...]`.
   The other addresses default to the same host and the cluster's ports.
4. `kiseki-admin nodes` shows `Joining (votes: control plane yes, audit log catching up)`, then `Active, has 31 % of its pieces, 12 of 30
   shards`. It never says "done" while something still moves.
5. Nobody restarts the old nodes. To put the new one into their list is optional.
6. Every answer is about what is so now: "node 7 is Active. It does not vote: there are 7 voters already."

**Who may:** a cluster admin, as for a drain (`storage_admin/drains.rs::who_may_drain`), recorded before and after (`audited`). **One at a time** (default), under the drain's lock (`one_drain`).

**Refused, with the reason and nothing changed**, if:
- the number is or was in the list; the host or an address is another node's;
- the address does not answer over mTLS, or shows another fabric id, a used disk or a group (`kiseki-raft/src/begin.rs::standing` tells `disk` and `has_group`);
- another node joins, a node drains, or the cluster is in maintenance;
- a node that answers does not know the command (section 9);
- **the cluster has one node** (A10): "a cluster of one node cannot grow. Make a cluster of three and copy the data." See below.

A member that is **away does not stop it**, and the answer names it. The new node becomes a learner and `Active`; whether it votes is section 5.
So a cluster of 3 with a dead node can add one and then drain the dead one (I-N4 counts three Active ones then).

**One node (A10).** Checked: with one peer `runtime.rs::runs_multi_node_raft` is false, the log is a `PersistentShardStore` in `raft/log`, and there is no Raft group. After a restart with a second peer the same node opens `RaftShardStore`, which does not read that log. In production it does not
get that far: `audit_membership_verdict` refuses, as the audit group's stored voters differ ("Membership is fixed at first boot"). In the dev and test profiles that is only a warning, and the node would start and not show its data. So: `node add` refuses, the start with a second peer **refuses in every profile** if `raft/log` of a single node is there (in J2), and `planning.md` and `nodes.md` say it.
To bring the log over would be a step of its own; not in this release. **Two nodes** do run Raft and can grow to three.

### The list

`ControlSnapshot` gets one field, absent until the first `node add`: number → {raft, data, fabric, mgmt, s3, ds and metrics addresses, fabric id, disk id, stage
`Joining` or `Active`, when, by whom}. New commands, at the end of `ControlCommand`: `AdmitNode`, `ActivateNode`, `CancelAdmission`. The first `AdmitNode` carries
the founding nodes too, so the list is complete in one entry. `KisekiNode` gets no field (postcard).

### `KISEKI_RAFT_PEERS` afterwards

| At a start | What happens |
|---|---|
| first start, empty disk | the addresses to begin with, or to wait at |
| the old, shorter list | right: the list comes from the node's own log or snapshot |
| it names evicted nodes | right, as today |
| longer, without the command | the node **starts**, does not use the unknown one, and warns with the command to run (Q2). Today it refuses (`runtime.rs::audit_membership_verdict`) |
| a member at another address | refused in production, as today |

Before the first `node add` everything goes by the setting as it does now.

### Every reader of the peer list

Each takes it once at start. Each gets one live source, `ClusterNodes` = (the list in the log if there is one, else the setting) less the evicted. It changes
on apply, by the hook that also tells of drains (`cluster_control/store.rs::on_draining_nodes`).

| # | Reader (in `runtime.rs` unless named) | Afterwards |
|---|---|---|
| 1 | `startup_peer_verdicts`, `raft_peer_verdict`, `own_binding_verdict` | stay: they check the setting itself |
| 2 | `audit_membership_verdict`, `configured_audit_members` | compare with the list |
| 3 | `config.rs::admin_forward_peers`: `ControlRaftRegistry`, audit forward, `with_cluster_control` | all nodes |
| 4 | `RaftShardStore.peers`: barriers, intents, `voter_peers`, watermark round, seals, committer resolvers | all nodes. `set_shard_voters` drops numbers it does not know: with an old list it would **lose a voter silently** |
| 5 | `OpenRaftLogStore::ensure_learners` and its caller | gone with stage 2 |
| 6 | `OpenRaftControlStore::new`, `OpenRaftAuditStore::open`, `Tended.voters` | all nodes (section 5) |
| 7 | `audit_origin_fabric_id` | own entry in the list |
| 8 | `cluster_size`, `defaults_for` (form of new chunks) | Active |
| 9 | `PlacementOverrides::beside` | its base stays as at the process start; nothing that reads goes by it any more (7.1) |
| 10 | `ClusteredChunkStore.peers`, `cluster_nodes_for_cfg`, `KISEKI_FABRIC_PEERS`, scrub oracle and repairer | all nodes; an unknown holder is silent, never lost |
| 11 | `ChunkEvacuation.nodes`, gateway `cluster_placement`, `with_target_copies`, `placement_nodes_for_slab` | Active |
| 12 | `ProxyClient.register_node`, `KISEKI_PEER_DATA_ADDRS` | all nodes; the call exists |
| 13 | inline-threshold `others` (I-SF1) | members of the shard (stage 2) |
| 14 | first-touch `active_nodes`, `bucket_maker.rs`, `by_itself/mod.rs`, `merges.rs`, `mover.rs` | Active |
| 15 | S3 redirects `compute_s3_peer_addrs`; native topology; pNFS `compute_storage_ds_addrs`, `compute_storage_ds_by_node`, `PnfsDrainRecall` | Active |
| 16 | "every node": reseal `Here.nodes`, `closing.rs::ask`, `maintenance.rs::shown`, `quota_counts.rs`, `split_driver.rs`, `forced/admin.rs` | all nodes, **joining ones too**. Today setting plus control-plane *voters*: a learner is missed |
| 17 | `cluster_member_ids`, `drains.rs::who_takes_over` | Active |
| 18 | metrics addresses, `NodeInfo.raft_peers`, web page | all, with the stage |
| 19 | keyservers: `KISEKI_KEYSERVER_AUDIT_ADDRS` | retirement finds it, as others name it; the page tells to add it |

Two questions stay apart: **who can have something** (all) and **who may get something** (Active). `ClusterNodes` has these two methods, and none that returns just "the nodes".

## 4. Identity

- The leader dials the address over mTLS: role `fabric`, a name that is the host, not revoked. The list keeps the fabric id **and the disk id** that it saw.
- The admin's certificate says that this host may join, the node's that it is this host. Neither is enough alone.
- An evicted number stays out: refused again at apply. A cancelled admission uses its number up too.
- Same host, new number, empty disk: allowed once the old number is evicted. So a broken machine is replaced.
- **Known hole, not new:** Raft connections check role and revocation, not which node it is (`runtime.rs::install_raft_tls`). So revoke an evicted node's certificate; the page has to say so. Step J11 binds them.

## 5. Control plane and audit log

- **Who has what.** The control plane is on **every** node: voters, and all others as learners. The audit log is on its **voters only** (default): 99 copies of each record are of no use. What `replicated_audit.rs` reads from its own copy, a node without one asks of a voter, as it forwards records already (`AuditForwarder`).
- **How many vote (J10b).** At most **7** (default: three may fail). The aim is the largest odd number that is not above 7 nor above the number of Active nodes: with 3 to 9 nodes 3, 3, 5, 5, 7, 7, 7. So the fourth node does not vote, and a group does not stay at an even number, which needs more answers and survives no more failures. It grows when enough learners hold
  everything for the next odd number, one vote after the other. Founding clusters keep the voters that they have, if 7 or fewer. **A cluster that is founded with more than 7 nodes begins with the 7 lowest numbers**; today all of them vote.
- Learner, caught up, voter, by `tend.rs::next`, which does this today for a node that lost its disk. It leaves out a node that was never a voter, and has a fixed map of addresses. Both change: the aim above, and addresses from the list.
- **A node's certificate binds to the list and not to the voters (J10a)**: `storage_admin.rs::admit_node`, the audit forward. Else a node that does not vote could record nothing (D32a). This comes before the first node joins.

### With a voter away (A9)

`change_keeps_quorum(complete, voters_after)` is asked **without the new node** too, for a promotion and for each seat that is taken over. Then a change is made only if the group could go on, and take it back, should the new node die at once:

| Voters, dead | Change | With the new one | Without it | |
|---|---|---|---|---|
| 3, none | 3 → 4 | 4 of 4 | 3 of 4 | made |
| 3, one | 3 → 4 | 3 of 4 | **2 of 4** | **not made.** The new node stays a learner |
| 3, one | 1, 2, ~~3~~ → 1, 2, 4 at once | 3 of 3 | 2 of 3 | made, if 3 drains or is removed |
| 5, one | 5 → 6 | 5 of 6 | 4 of 6 | made (on the way to 7) |
| 5, two | 5 → 6 | 4 of 6 | **3 of 6** | not made |
| 2, one | 1, ~~2~~ → 1, 4 | 2 of 2 | 1 of 2 | not made, and cannot be: of the old two, both are needed. Forced removal is the way, as today |

- **For a seat that is taken over the second question is one of safety, not only of going on.** Voters 1, 2, 3, of which 1 and 2 hold everything, and 4 takes the seat of 1. The first question says yes: 2 and 4 are two of three. If 4 then loses its disk, which F2 allows before the group is repaired, 3 and 4 are a majority that lacks what was committed. The second question says no (Lean: `second_question`, `replace_needs_the_second_question`). For a voter more it is about going on: without the new node those that lack something are never a majority (`promote_half`).
- **The seat of a voter that goes is taken over in one change** (joint consensus: `ChangeMembers::ReplaceAllVoters`, for which each new voter has to be a learner already; openraft 0.10.0-alpha.21 makes one joint step of it; it needs the majority of the old set and of the new one). While it is under way, 1 and 2 are a majority of both sets, whether 4 lives or not. So nothing is worse than before.
- **When:** the dead node drains or is removed by force (`Left`), and a learner holds everything. Without a drain: the learner waits, and `node add` and `nodes` say "node 4 is Active and does not vote, because node 3 does not answer. Bring node 3 back, or drain it: `kiseki-admin node drain 3`".
- The same for a voter that is alive and drains: a learner takes its seat in one change. Without a learner the group shrinks, as today.

### A join that is cancelled (A8)

`tend.rs::Seats` adds each voter that the group ever had and that is missing, unless it is in `Left`. So **a cancelled number goes into `Left`**, which each node fills from the control plane's state when it applies `CancelAdmission` (today: evicted ones only), for both groups. `Seats` takes its aim from the list, so what is not in the list is not added in any case.
The node that was cancelled hears it (`next` lets one that is in `Left` and answers hear it as a learner), says so, and ends. It counts as gone after 15 s of silence or 60 s (`ENDED_AFTER`, `VOTES_ON_FOR`).

| Crash after | What is left | Who goes on |
|---|---|---|
| `AdmitNode` | an entry, no Raft change | the next leader's `tend` |
| learner added | a learner, no vote | the same |
| it holds everything, no `ActivateNode` | a learner that gets nothing | the control plane's leader submits it again |
| `ActivateNode` | Active | the movers, in steps of their own; `tend`, if a vote is due |
| joint configuration | both majorities count | `tend.rs::finish_change`. It keeps a voter that was taken out as a learner; `tend` then removes it if it is in `Left` |
| vote in one group only | each group has its own aim | the same |

### A retention hold with nodes away (J10c)

**Found while checking 100 nodes.** A hold is acknowledged when **every** replication target of the control plane has it (`cluster_control/store.rs::wait_for_voters_applied`: all of `m.replication`, learners too). With one node of 100 away, no hold could be set. To wait for the voters only would be **wrong**: a learner that is cut off still believes in its last leader,
so its fence stays open (`caught_up_with_leader` asks for a known leader, and a learner never starts an election), and it frees what the hold covers.

So the fence gets a time: a node's reclaim for `Cover::Holds` is open only for **30 s** (default) after the *start* of its last confirmation at the control plane's leader (`read_barrier`; `current.rs` has the rounds). A hold is acknowledged when every node has it, or, for those that do not answer, when 30 s and a margin of 5 s have passed since it was committed: then they
can free nothing until they have asked, and then they have it. `reclaim_permitted(holds, behind)` stays; `behind` is true as well when the confirmation is too old.

## 6. Shards

1. While `Joining`: no seat. Its copy of the control plane has the map of shards and their members.
2. `ActivateNode` needs I-N10 and no vote. Each living node says that it has applied `AdmitNode` and reaches the new one (pattern: `maintenance.rs::shown`), and the new one reaches a member of each shard.
3. Until then S3, NFS, pNFS and native ports are **closed** (default). A load balancer sees a closed port; no client gets 503.
4. Then it answers everything with no seat, by asking a member. That is stage 2's mechanism, and I-N11.
5. Stage 2's mover finds it empty and moves seats to it. **The member list of a shard is the one truth of where it is**; the list of nodes only says who may get a seat.

**Room for names.** A shard has the same size on each member, so a node helps by taking whole seats: its share is 3S/N of S shards. One big shard gives no room until it
is split (ADR-033 §3b). `kiseki-admin nodes` shows seats and bytes per node, so this can be seen.

### What is needed from stage 2

| # | Need |
|---|---|
| N1 | **Move one member** to another node: open there only, learner from the shard base, caught up, vote (I-N9), new member list, old one out. One per shard, I-SF4's cap, recorded, survives a crash of any node |
| N2 | **Remove the replica that left**: log, rows, views, small files, snapshot; only when the new list is in force and its members are complete. Also if the node was off for a week |
| N3 | Member list and Raft group: which changes first. An asked node that is no member says so, and the asker looks again |
| N4 | The mover takes targets from "may get something" and decides by **bytes** of names and small files |
| N5 | A node with **no seat** answers all protocols (I-N11) |
| N6 | **"Does a live row name this chunk, and with which nodes?"**, asked of a member of every shard of the tenant at a confirmed tip, failing if one is silent |
| N7 | A chunk's place comes with its row from the member, not from a local index |
| N8 | New shards open on their members only; a split waits for these, not for every node |
| N9 | Bootstrap shard and audit segments follow the rule, or are named as exceptions |

## 7. Chunks

### 7.1 New chunks
- The **row names the nodes**; reads, scrub and repair go by it. So two writers that see different lists for a second are both right. A node that was cut off goes on with the old list, and its chunks are complete on old nodes.
- **Who reads goes by the place in the row, always (A2; stage 2 design 5.2).** "At the computed place" differs between nodes after a growth: an old process computes three copies over five nodes, the new one EC 4+2 over six.
- `PlacementOverrides` keeps only rows that differ from a fixed rule, whose base stays until the process ends. It is left as a hint for writes that share content, where a wrong one costs an extra copy. From 10 to 100 nodes without a restart nearly every new chunk would be an entry, so it is **bounded** (default: a million entries, the oldest go). Before J5 a test has to hold that no read asks it.

### 7.2 From 5 to 6 nodes
New chunks are EC 4+2 from `ActivateNode` on; old ones keep three copies (`defaults.rs::stored_as`). A write then needs 4 answers and not 2, and a cluster of 6 cannot drain. `node add` of the sixth says both and wants `--yes`.

### 7.3 A full cluster if nothing moves
Placement does not look at free space (`placement.rs::pick_placement`). N nodes of size C with the free part f:
- without moving, the new node is worth **f·C**, not C: the old ones are full again that soon;
- at f = 0 it is worth **nothing**. Three copies need 2 answers, EC 4+2 needs 4, and one node has room. Writes go on failing.

So **moving is part of a useful first version**.

### 7.4 Moving, and freeing
**Move** exists for the drain: copy, check at the target, then change the row by compare-and-set (`drain_driver.rs::copy_slot`, `LogCommand::RelocateChunkFragment`). New is a planner beside
`plan_relocation`: for a live row, `pick_placement` over the Active nodes at the **row's own width**; if that has a node that the row lacks, move one piece to it from a node that it does not have. This moves about 1/(N+1)
of the pieces and then stops by itself. Shard leaders do it, after any drain's work, at `rebalance_rate_mb_s` (50 by default; read today by `devices.rs`). At 50 MB/s one TB takes 5.6 hours.

**After the change of the row the mover renews the piece at its target (A7)** (`AsyncChunkOps::is_held_at` with the target alone: the node keeps what it has as if it had been written now, and says whether it has it), always and not only if it took long. The target can have been freeing an old surplus piece there, on an answer from just before the change. If the piece is still there, that takes the mark off it, and every later question is answered by the new row. If it is gone, it is copied again. The source
still has its piece: it goes only when every piece that the row places was seen (`pieces_unseen`). If the mover dies in between, scrub makes the piece again, from the source or the others.

**Free** is missing, also after a drain that was cancelled: the old node keeps the bytes for ever. New: `SurplusSweep`, by I-C10. Ask (N6), look at every piece that the rows place, mark as dying
(`dying.rs`), wait the grace period and for `all_decided`, ask and look again, ask whether rows moved meanwhile (`Moved`), `surplus_piece_may_go`, and free within 60 s of the answer. Then `extra_copy_may_go` (stage 2 design 7.3): one rule for surplus pieces, small bytes and replicas that left. A retention hold does not stop it (owner, section 14). It acts on **positive evidence**, never because a row is not found.

> **Danger for the two sweeps that exist.** `ReclaimSweep` decides "from all shards", and gets them from `hosted.shard_ids()` (`runtime.rs`, GH #36 block); `OrphanSweep` reads local rows too. After stage 2 a node hosts few
> shards, "no live row" is the normal case, and **every holder that does not host the chunk's shard would free its piece of a live chunk**. If more of them do than the chunk can lose, it is gone. The proof does not notice: `BridgeReclaimFenceKernel::GcByKernel` *assumes* that the count is positive
> while any state references the chunk, and stage 2 takes the ground from that. Both sweeps must ask (N6) **before the first learner is dropped**, with a planted bug for it.

## 8. Nodes that are down, and two things at once

- **An old node was down during the join:** it has the old setting. It must apply the list from log or snapshot before it leads, sweeps or answers. If it lost its disk too, `tend` takes it in again.
- **The new node dies while `Joining`:** it waits. `node add cancel 7` takes it out (section 5); its number is used up. It never had a vote that the others need, unless it voted already, and then they are a majority without it. **After `Active`** it is a node like any other: repair or drain it.
- **A second `node add`:** refused while one is `Joining`, allowed while pieces and seats still move.

| At the same time | Rule |
|---|---|
| drain | neither starts while the other runs. 3 or 6 nodes: add first, then drain |
| split, merge | go on; a joining node has no seat (N8) |
| maintenance | `node add` refused; both movers pause |
| key retirement | counts from `AdmitNode` on and must say "nothing left"; destroying is refused until it answers (I-N8) |
| shred | the same: in every list of nodes from `AdmitNode` on |
| retention hold | with nodes away it takes up to 35 s (J10c). Until J10c: `submit_and_wait_for_voters` waits for learners too, and a dead new node makes it time out |
| forced removal | refused while a node joins, and the other way round |

## 9. Mixed versions

- An older node stops its control plane at a command that it does not know. So `node add` asks each node that answers by a new internal call (`Knows`, the one that stage 2 has; an older one says `Unimplemented`), and is refused with "upgrade node 3 first". One that was away and is old says so when it comes back.
- The field is left out of the snapshot while empty, so an upgrade alone changes nothing. `upgrades.md` lists `node add` under "what needs all nodes upgraded first"; there is no way back after it.
- Order: all nodes upgraded, stage 2 switched on, then `node add`.

## 10. At 100 nodes (both designs)

Everything here is from reading and arithmetic. **Nothing was measured; the largest cluster that I saw in the tests has 20 nodes.** S is the number of shards.

| What | At 100 nodes | Holds? |
|---|---|---|
| votes of control plane and audit log | all 100 today, so 51 answers for each entry; also in a cluster that is founded so | **no** → 7, J10b |
| audit log on every node | 99 copies of each record | **no** → voters only, J10b |
| control plane to 99 learners | 2 heartbeats a second each, about 200 small messages a second at one node; each entry 99 times | yes. Its size grows with shards, buckets and tenants, on each node: not measured |
| a retention hold waits for every node | one node away: no hold can be set | **no** → J10c |
| names, small files, shard logs | on 3 nodes each, so each node has 3S/100 shards | yes, that is stage 2 |
| requests from a node without the shard | 97 of 100 | one round trip more each; a small object two. To be measured |
| **each look has the position of every shard of its namespace (A4)** | a bucket of 64 shards: 64 positions. In shared rounds: for each bucket and node one at a time, whatever the number of requests. At worst 100 nodes x 1,000 rounds a second at each shard's leader | **not shown.** The more shards a bucket has for speed, the more each look asks. Measure with 64 shards before the release. If it does not hold: buckets without directories and rights lists need only the shard of the name, which is an argument (and a mark in the map) of its own |
| one silent shard makes a look at any name of its bucket unavailable | as today | yes, but it is seen more often with more shards |
| `ChunkUse`, `Moved` | each node asks each shard's leader in each pass that has something to free; 1,024 ids in a question; the shards decide on one shared moment (`Moment::at_full`) | the questions yes. **One shard without a quorum stops freeing everywhere**, as today. With thousands of shards that is less rare. Asking only the shards of the chunk's tenant would help; later |
| filters for orphans | for each node its own (stage 2 design 6.2): at 10 million ids on a node 12 MB a day. All ids to all nodes would be about 33 times that (a chunk has 3 copies on 100 nodes) | yes, with the filter by node |
| quotas: each node asks all others each second | 99 questions a second at each node, 9,900 in the cluster, and a node that is away costs 0.9 s of waiting in each round, at the same time as the others | probably; measure. Beyond some hundred: no |
| clock watch | each asks all, every 10 s | yes |
| maintenance, `Knows`, reachability, list of a forced removal | one round of 99 questions, by hand | yes. **A node that is away is normal at 100**: each has to name it and go on, as they do |
| `SeatsOnly`, retirement of a key | need an answer of every node that is not evicted | yes, and they wait for one that is away. That is meant |
| closing a merged shard | every node today; members only after stage 2 | yes |
| `HasShard`, asked of everybody | only if the record is no help; one round for each shard at a time | yes |
| moves at once | max(1, N/10) = 10 (I-SF4); each at the rate of the devices | yes. Below 20 nodes one at a time |
| planner for pieces | one pass over all rows for each node that joins; 1 of 101 pieces moves | yes |
| `PlacementOverrides` | an entry for nearly each chunk after much growth without restarts | **no** → bounded, 7.1 |
| `node add`, one at a time | 97 commands from 3 to 100; each waits for the join and not for the moves | yes; found a large cluster large |
| connections | 99 at each node | yes |

There is no limit of nine nodes any more. What limits the release is what was measured, so `planning.md` names the largest size that a test had.

## 11. Steps

**The order of these and of stage 2's steps is `phase-32-order.md`.** Each can be merged alone. Until J9 `node add` in production says "not available yet, nothing was changed".

| Step | What | Needs stage 2? |
|---|---|---|
| J0 | Lean: rf with time (G78), F2, `stepGrowth`, its bridge. No Rust. In work | no |
| D0 | Specs of both designs in one go: all new rows, index, findings, amendments (stage 2 calls it S0) | no |
| J1 | `ClusterNodes`; all readers take it, contents as today. A gate forbids `cfg.raft_peers` elsewhere | no. **Must be merged before S1**, both change `raft_shard_store.rs` |
| J2 | The list, three commands, `Knows`, refusals (one node too), records, check of the setting against the list; cancelled numbers in `Left` | no |
| J10a | Certificates bind to the list: `admit_node`, audit forward, key counts. Adversary first | no; **before J4** |
| J3 | `join_kernel.rs` with unit and bridge; `tend` calls it, with and without the new node, for each promotion and each seat that is taken over, and counts over the new set by node; the seat of a voter that goes is taken over in one change; cancel | no |
| J10b | At most 7 voters, odd; founding with more; audit log on its voters only, reads ask a voter | no |
| J10c | The fence for holds has a time; a hold is acknowledged with nodes away. Adversary first | no |
| J4 | `Joining` → `Active` with its kernel, closed ports, cancel, `nodes` | no to build; N5 to be of use |
| J5 | New chunks go to Active nodes; 5 to 6 | no |
| J6 | Planner for pieces, rate, progress | no |
| S-a | Both existing sweeps ask members (N6) | **part of stage 2, before it drops a learner** |
| J7 | `SurplusSweep` with kernel and bridge; the mover renews its target (A7); `extra_copy_may_go` | **yes, S5 and S8.** On local rows it would be right today and destroy data the day stage 2 lands |
| J8 | Seats move to the new node | **yes, N1 to N4** |
| J9 | Allowed in production; `nodes.md`, `planning.md`, `upgrades.md` | **yes, all above** |
| J11 | Raft callers bound to the list | after the release |

**Smallest honest version for a full cluster: J0 to J10 (J10 comes before J4).** If stage 2 slips, J0 to J6 would be true with the words "for a cluster that is not full; gives no room for names". I advise against releasing that.

## 12. Scenarios (real servers, mTLS, production profile)

`ClusterHarness::grow` refuses mTLS and restarts every node; it must be rewritten. The harness can set `KISEKI_PROFILE`; whether a whole mTLS cluster runs in it as `production` was not checked.

1. 3 nodes, clients write all the time, `node add 4`, then 5: no restart, no client error, every acknowledged write read back from every node. Votes: 3 and one learner, then 5. (I-N9, I-N11)
2. 4 nodes with full data disks, writes refused; add a fifth: writes work again, space on the old ones falls, each object reads from each node. (I-C10)
3. The same for names: many shards, full system disks; bytes of names on the old nodes fall.
4. 5 to 6, **nobody restarts**: old and new objects, three copies and EC 4+2, read through the sixth node and through each other, also with two nodes stopped. (A2)
5. 3 nodes, one dead: add a fourth. It is Active and does not vote, and says why. **Kill it: the two others go on.** Start it again, drain the dead one: the fourth has its vote, in one change; nothing lost. Kill the leader in the middle of that change. (A9)
6. Kill the control plane's leader, the new node, a source, at each row of the table in section 5; it goes on, or cancel works. After a cancel: wait ten ticks, change the leader of both groups, restart a node: 7 is not added again, in no group. (A8)
7. An old node is down during all of it and comes back with the old setting.
8. Refused, nothing changed: used or evicted number, wrong or revoked certificate, used disk, second join, drain, maintenance, old version.
9. Longer setting without the command: starts, warns, no piece goes to the unknown node.
10. Retire a key while a node joins: destroying is refused until it answers. (I-N8)
11. One chunk, two buckets in different shards, one row moved and the other not: the old node **keeps** its piece. (I-C10)
12. A piece moves to a node that has an old surplus piece of it and is about to free that; the shard has no quorum for longer than the grace period. At the end the row's piece is there. (A7)
13. Nine nodes: seven vote; an operation through each of the others is on record; a voter drains and a learner has its vote. Founded with nine: the same. (J10)
14. A hold is set while one node is cut off: it is acknowledged, and the node that was cut off frees nothing that it covers, neither before nor after it is back. (J10c)
15. `node add` on a cluster of one, and a start of it with a second peer: refused, with the reason, and its data still reads. (A10)
16. At the next larger size that the machine carries (20 nodes were done): join, a bucket of 64 shards from all nodes; print what section 10 calls "measure".

**Planted bugs, each to be caught:** kernel replaced by `true` in `tend` (6); promote before caught up; "every node" without the joining one (10); joining node counts for I-N4; placement before Active; a read goes by the computed place (4); `change_keeps_quorum` asked only with the new node (5); add and remove in two changes (5); cancelled number not in `Left` (6); the target not renewed after the change (12); the binding still to voters (13); a hold waits for voters only, without the time of the fence (14);
row changed before the copy is checked; sweep frees on "no row found" (11); sweep takes one shard's word (11); sweep does not look at the other pieces; no grace period; `set_shard_voters` drops an unknown voter; evicted number admitted;
"not found" from a node without a seat (1); record after the act; list from the setting and not from the log (7).

## 13. What stays out

- Old chunks from three copies to EC (ADR-005; rewrites data). Placement by free space: with unequal nodes the smallest is full first; needs weights in the list, after the release.
- Several nodes at once: one after the other is enough, as the moves overlap. A new host under an old number (I-N1). A node that adds itself: who may join is an admin's decision.

## 14. What the owner decided (2027-01-02)

1. **An extra copy may go while a retention hold exists,** if it is proven that the data is complete without it. This is for surplus pieces, for small files of a shard that left a node, and for that shard's replica (three-nodes design 7.3).
   The hold keeps the chunk, complete, where its row says. So nothing of the strict variant is built.
2. **A longer setting without the command** starts with a warning (architect default). The unknown node gets nothing, and a restart takes no good node away.

## 15. What the review changed (rev 2)

| | Change | Where |
|---|---|---|
| A2 | reads go by the row's place; the index is a bounded hint for writes | 7.1, scenario 4 |
| A7 | the mover renews its target after the change; frees within 60 s of the answer; `moved` in the kernel | 7.4 |
| A8 | a cancelled number goes into `Left` in both groups | 5, 8 |
| A9 | the kernel is asked without the new node too, for a promotion and for each seat that is taken over; the seat of a dead voter is taken over in one change; `Active` does not need a vote | 1 (I-N10), 5 |
| A10 | one node: refused, in every profile, and the docs say so | 3 |
| A11 | one rule for extra copies; the owner has answered (14) | 7.4, 14 |
| A12 | hypotheses with names | 2 |
| Low | no second text of I-N11; J1 before S1 is a condition; J7 needs S5 and the rule of A7 | 1, 11 |
| J10 | in this release, before J4, in three parts; no limit of nine nodes; 100 nodes checked | 5, 10, 11 |
| New | holds with nodes away (J10c); the audit log on its voters only | 5 |

A1, A3, A4, A5, A6 and A13 are in the stage 2 design. None was turned down. **A9 is a little different from the decision:** it is not "a voter is away", but "the others would be no majority without the new one". So with one of five away the group still grows to seven, and with one of three away it does not grow.

**Not checked:** that openraft's `ReplaceAllVoters` behaves as its text says when the leader dies in the middle (scenario 5 does); every place that reads the audit log's own copy; whether the key members and keyservers bind to voters anywhere else; nothing was measured.
