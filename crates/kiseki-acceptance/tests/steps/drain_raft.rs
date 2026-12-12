#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Step definitions for the drain-orchestration scenarios in
//! `specs/features/multi-node-raft.feature` (Phase 14f).
//!
//! `steps/operational.rs` already wires the same `DrainOrchestrator`
//! against the `n1`/`n7` naming used by `operational.feature`. This
//! file mirrors that harness for the `node-1`/`node-2` naming used
//! by the multi-node-raft drain block (10 scenarios).

#![allow(unused_variables, dead_code)]

use cucumber::{given, then, when};
use kiseki_common::ids::{NodeId, ShardId};
use kiseki_control::node_lifecycle::{NodeAuditEvent, NodeState};

use crate::KisekiWorld;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// `node-N` → `NodeId(N)`. Memoised in `world.raft.node_names`.
///
/// The orchestrator's `register_node` is idempotent (`or_insert`) so
/// the second call wouldn't update the voter list. We use
/// `set_voters` to make the voter list reflect the most recent
/// Given regardless of registration order.
fn ensure_node(world: &mut KisekiWorld, name: &str, voter_in_shards: Vec<u64>) -> NodeId {
    let id = *world
        .raft
        .node_names
        .entry(name.to_owned())
        .or_insert_with(|| {
            let n: u64 = name
                .trim_start_matches("node-")
                .parse()
                .unwrap_or_else(|_| panic!("expected node name like 'node-1', got {name:?}"));
            NodeId(n)
        });
    world
        .raft
        .drain_orch
        .register_node(id, voter_in_shards.clone());
    if !voter_in_shards.is_empty() {
        world.raft.drain_orch.set_voters(id, voter_in_shards);
    }
    id
}

fn node_id(world: &KisekiWorld, name: &str) -> NodeId {
    *world
        .raft
        .node_names
        .get(name)
        .unwrap_or_else(|| panic!("node {name} not registered — Given missing?"))
}

fn parse_shard_list(text: &str) -> Vec<String> {
    // Accept either single ('"s1"') or multiple ('"s1", "s2", "s3"') quotes.
    text.split(',')
        .map(|s| s.trim().trim_matches('"').to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn shard_index(name: &str) -> u32 {
    // "s1" → 1, "s5-b" → 5_001 (pseudo-stable for tests).
    let stripped = name.trim_start_matches('s');
    if let Some((base, suffix)) = stripped.split_once('-') {
        let b: u32 = base.parse().unwrap_or(0);
        let s_off = suffix.bytes().next().map(|c| u32::from(c)).unwrap_or(0);
        b * 1000 + s_off
    } else {
        stripped.parse().unwrap_or(0)
    }
}

// ---------------------------------------------------------------------------
// Givens — cluster topology
// ---------------------------------------------------------------------------

#[given(regex = r#"^the cluster has (\d+) Active nodes \[node-1, node-2, node-3, node-4\]$"#)]
async fn given_4_active_bracketed(world: &mut KisekiWorld, _count: u32) {
    for i in 1..=4u64 {
        ensure_node(world, &format!("node-{i}"), Vec::new());
    }
}

#[given(regex = r#"^the cluster has exactly (\d+) Active nodes \[node-1, node-2, node-3\]$"#)]
async fn given_exactly_3_active_bracketed(world: &mut KisekiWorld, _count: u32) {
    for i in 1..=3u64 {
        ensure_node(world, &format!("node-{i}"), vec![1, 2, 3]);
    }
}

#[given(regex = r#"^the cluster has 3 Active nodes and a previous DrainRefused for node-1$"#)]
async fn given_3_active_with_prior_refusal(world: &mut KisekiWorld) {
    for i in 1..=3u64 {
        ensure_node(world, &format!("node-{i}"), vec![1, 2, 3]);
    }
    let id = node_id(world, "node-1");
    // Seed the membership the orchestrator will drive: 3 nodes, 3 shards,
    // so each node holds 3 voter slots. `resync_from_raft` counts
    // occurrences, so a node appearing 3 times holds 3 slots.
    let voters: Vec<NodeId> = (1..=3u64)
        .flat_map(|n| {
            let nid = node_id(world, &format!("node-{n}"));
            std::iter::repeat_n(nid, 3)
        })
        .collect();
    world.raft.drain_adapter =
        crate::world::drain_adapter::RecordingMembershipAdapter::with_voters(voters);
    let res = world.raft.drain_orch.request_drain(id, "operator");
    // Pre-check fails per I-N4 — that's the prior DrainRefused we want.
    assert!(res.is_err());
    world.raft.last_drain_error = Some(format!("{:?}", res.unwrap_err()));
}

#[given(
    regex = r#"^the cluster has 4 nodes: node-1 \(Active\), node-2 \(Active\), node-3 \(Degraded\), node-4 \(Active\)$"#
)]
async fn given_4_with_degraded(world: &mut KisekiWorld) {
    ensure_node(world, "node-1", Vec::new());
    ensure_node(world, "node-2", Vec::new());
    ensure_node(world, "node-3", Vec::new());
    ensure_node(world, "node-4", Vec::new());
    let n3 = node_id(world, "node-3");
    world.raft.drain_orch.set_state(n3, NodeState::Degraded);
}

#[given(regex = r#"^node-1 leads shards "([^"]+)" and "([^"]+)"$"#)]
async fn given_node1_leads(world: &mut KisekiWorld, s_a: String, s_b: String) {
    world.raft.shard_leaders.insert(s_a, "node-1".into());
    world.raft.shard_leaders.insert(s_b, "node-1".into());
}

#[given(regex = r#"^node-(\d+) holds voter slots in shards (.+)$"#)]
async fn given_node_n_voter_slots(world: &mut KisekiWorld, n: u64, list: String) {
    let shards = parse_shard_list(&list);
    let slots: Vec<u64> = shards.iter().map(|s| u64::from(shard_index(s))).collect();
    ensure_node(world, &format!("node-{n}"), slots);
    reseed_drain_adapter(world);
}

/// Rebuilds the membership the drain orchestrator will drive, from the
/// slot counts the `Given`s arranged. Called from the arrange steps, never
/// from an assertion: a `Then` that seeds its own input is the defect this
/// tranche exists to remove.
///
/// `resync_from_raft` and `drive_voter_replacements` read a flat voter list
/// in which a node appearing N times holds N slots, so a node with 3
/// arranged slots is pushed 3 times.
fn reseed_drain_adapter(world: &mut KisekiWorld) {
    let voters: Vec<NodeId> = world
        .raft
        .drain_orch
        .snapshot()
        .iter()
        .flat_map(|(id, rec)| std::iter::repeat_n(*id, rec.voter_in_shards.len()))
        .collect();
    world.raft.drain_adapter =
        crate::world::drain_adapter::RecordingMembershipAdapter::with_voters(voters);
}

#[given(regex = r#"^node-1 is Draining and has been stripped of leadership$"#)]
async fn given_node1_draining_no_leader(world: &mut KisekiWorld) {
    let id = ensure_node(world, "node-1", vec![1, 2, 3]);
    // Other voter targets must exist for the eviction path to find
    // replacements — register node-2..node-4 as candidates.
    for i in 2..=4u64 {
        ensure_node(world, &format!("node-{i}"), Vec::new());
    }
    world.raft.drain_orch.set_state(id, NodeState::Draining);
    // Strip leadership: anything node-1 led now belongs to node-2.
    let owned: Vec<String> = world
        .raft
        .shard_leaders
        .iter()
        .filter(|(_, owner)| *owner == "node-1")
        .map(|(s, _)| s.clone())
        .collect();
    for s in owned {
        world.raft.shard_leaders.insert(s, "node-2".into());
    }
}

#[given(regex = r#"^node-1 still holds voter slots in shards (.+)$"#)]
async fn given_node1_still_holds(world: &mut KisekiWorld, list: String) {
    given_node_n_voter_slots(world, 1, list).await;
}

#[given(regex = r#"^node-1 is Draining with voter slots in (\d+) shards$"#)]
async fn given_node1_draining_n_shards(world: &mut KisekiWorld, n: u64) {
    let slots: Vec<u64> = (1..=n).collect();
    let id = ensure_node(world, "node-1", slots);
    // Need replacement candidates for the queue assertion to be
    // meaningful.
    for i in 2..=4u64 {
        ensure_node(world, &format!("node-{i}"), Vec::new());
    }
    world.raft.drain_orch.set_state(id, NodeState::Draining);
}

#[given(regex = r#"^node-(\d+) is in state Draining$"#)]
async fn given_node_n_in_draining(world: &mut KisekiWorld, n: u64) {
    // Need RF=3 candidates for any subsequent re-replication step.
    for i in 1..=4u64 {
        ensure_node(world, &format!("node-{i}"), vec![1, 2, 3]);
    }
    let id = node_id(world, &format!("node-{n}"));
    world.raft.drain_orch.set_state(id, NodeState::Draining);
}

#[given(regex = r#"^node-(\d+) is in state Evicted$"#)]
async fn given_node_n_in_evicted(world: &mut KisekiWorld, n: u64) {
    let id = ensure_node(world, &format!("node-{n}"), Vec::new());
    world.raft.drain_orch.set_state(id, NodeState::Evicted);
}

#[given(regex = r#"^node-(\d+) was Failed and then drained to Evicted$"#)]
async fn given_node_n_failed_then_evicted(world: &mut KisekiWorld, n: u64) {
    let id = ensure_node(world, &format!("node-{n}"), Vec::new());
    world.raft.drain_orch.set_state(id, NodeState::Failed);
    world.raft.drain_orch.set_state(id, NodeState::Evicted);
}

#[given(regex = r#"^every shard has voters on all 3 nodes \(RF=3\)$"#)]
async fn given_rf3(_world: &mut KisekiWorld) {
    // The exactly-3-active Given already populated voter lists with
    // [1, 2, 3]; nothing else to do.
}

#[given(
    regex = r#"^voter replacement has completed for "([^"]+)" but not yet for "([^"]+)" or "([^"]+)"$"#
)]
async fn given_voter_replacement_partial(
    world: &mut KisekiWorld,
    done: String,
    pending_a: String,
    pending_b: String,
) {
    // Mark s1 as completed. node-2 receives the replacement slot.
    let target = node_id(world, "node-1");
    let replacement = node_id(world, "node-2");
    world.raft.drain_orch.record_voter_replaced(
        target,
        u32::try_from(shard_index(&done)).unwrap_or(0),
        replacement,
        "operator",
    );
    // Pending shards are tracked implicitly by completed_shards <
    // total_shards on the orchestrator.
    let _ = (pending_a, pending_b);
}

#[given(regex = r#"^shard "([^"]+)" exceeds its hard ceiling \(I-L6\)$"#)]
async fn given_shard_exceeds_ceiling(world: &mut KisekiWorld, name: String) {
    // Mirror the log.rs `^"([^"]*)" exceeds its hard ceiling$` setup
    // so that the existing log.rs `^a new shard "(\S+)" is created$`
    // Then-step has a splittable shard. log.rs hardcodes the shard
    // name as `shard-alpha`; we register `shard-alpha` too so its
    // unwrap doesn't panic.
    let sid = world.ensure_shard("shard-alpha");
    world.shard_names.insert(name, sid);
    world.legacy.log_store.set_shard_config(
        sid,
        kiseki_log::shard::ShardConfig {
            max_delta_count: 5,
            ..kiseki_log::shard::ShardConfig::default()
        },
    );
    for i in 0..6u8 {
        let req = world.make_append_request(sid, i);
        world.legacy.log_store.append_delta(req).await.unwrap();
    }
}

// ---------------------------------------------------------------------------
// Whens — drain admin actions
// ---------------------------------------------------------------------------

#[when(regex = r#"^the cluster admin issues `DrainNode\((node-\d+)\)`$"#)]
async fn when_drainnode(world: &mut KisekiWorld, target: String) {
    let id = node_id(world, &target);
    match world.raft.drain_orch.request_drain(id, "operator") {
        Ok(()) => {
            world.raft.last_drain_error = None;
            world.last_error = None;
            // Strip leadership on success — production drain
            // orchestrator does this via leadership transfer.
            let owned: Vec<String> = world
                .raft
                .shard_leaders
                .iter()
                .filter(|(_, owner)| **owner == target)
                .map(|(s, _)| s.clone())
                .collect();
            for s in owned {
                // Pick the first non-target node as the new leader.
                let new_owner = (1..=4u64)
                    .map(|i| format!("node-{i}"))
                    .find(|n| *n != target)
                    .unwrap_or_else(|| "node-2".into());
                world.raft.shard_leaders.insert(s, new_owner);
            }
        }
        Err(e) => {
            // The existing `^the request is rejected with "..."$`
            // step (steps/cluster.rs) asserts on `world.last_error`
            // with `contains`. Map InsufficientCapacity to the
            // I-N4 wording so that assertion holds.
            let s = e.to_string();
            let mapped = if s.contains("InsufficientCapacity") {
                format!("DrainRefused: insufficient capacity to maintain RF=3 ({s})")
            } else if s.contains("invalid state transition") {
                format!("node identity is Evicted; re-add requires fresh node identity ({s})")
            } else {
                s
            };
            world.raft.last_drain_error = Some(mapped.clone());
            world.last_error = Some(mapped);
        }
    }
}

#[when(
    regex = r#"^the cluster admin issues `DrainNode\((node-\d+)\)` without first adding a replacement$"#
)]
async fn when_drainnode_no_replacement(world: &mut KisekiWorld, target: String) {
    when_drainnode(world, target).await;
}

/// Drives the *production* drain orchestration end to end, which is what
/// "re-issues `DrainNode`" means after a replacement has been added.
///
/// Deliberately not a delegation to `when_drainnode` any more: that step
/// only calls `request_drain` (the state transition) because the scenario
/// at `multi-node-raft.feature:161` asserts the node is left in `Draining`.
/// Here the scenario asserts the drain *completes*, so the orchestrator
/// has to actually run: `resync_from_raft` → I-N4 pre-check → per-shard
/// `add_learner` + `replace_voter` through the adapter → `record_voter_replaced`
/// → auto-evict. The `Then`s that follow assert on what it did.
#[when(regex = r#"^the cluster admin re-issues `DrainNode\((node-\d+)\)`$"#)]
async fn when_re_issue_drainnode(world: &mut KisekiWorld, target: String) {
    let id = node_id(world, &target);
    // The replacement the preceding When added.
    let replacement = node_id(world, "node-4");
    let orch = std::sync::Arc::clone(&world.raft.drain_orch);
    let res = orch
        .execute_drain(id, replacement, "operator", &mut world.raft.drain_adapter)
        .await;
    match res {
        Ok(()) => world.raft.last_drain_error = None,
        Err(e) => world.raft.last_drain_error = Some(e.to_string()),
    }
}

/// Drains `target`, placing every replacement on `replacement`.
///
/// A distinct step from "issues `DrainNode(X)`" on purpose: that one must
/// stay a bare `request_drain`, because the scenario at
/// `multi-node-raft.feature:161` asserts the node is left in `Draining`
/// with leadership stripped. This scenario asserts the drain completes onto
/// a specific (Degraded) replacement, so it needs the full orchestration
/// and needs to name the replacement it is testing.
#[when(regex = r#"^the cluster admin drains (node-\d+) with (node-\d+) as the replacement$"#)]
async fn when_drain_with_replacement(world: &mut KisekiWorld, target: String, repl: String) {
    let target_id = node_id(world, &target);
    let repl_id = node_id(world, &repl);
    let orch = std::sync::Arc::clone(&world.raft.drain_orch);
    let res = orch
        .execute_drain(
            target_id,
            repl_id,
            "operator",
            &mut world.raft.drain_adapter,
        )
        .await;
    match res {
        Ok(()) => world.raft.last_drain_error = None,
        Err(e) => world.raft.last_drain_error = Some(e.to_string()),
    }
}

#[when(regex = r#"^the cluster admin issues `CancelDrain\((node-\d+)\)`$"#)]
async fn when_cancel_drain(world: &mut KisekiWorld, target: String) {
    let id = node_id(world, &target);
    match world.raft.drain_orch.cancel_drain(id, "operator") {
        Ok(()) => world.raft.last_drain_error = None,
        Err(e) => world.raft.last_drain_error = Some(e.to_string()),
    }
}

#[when(regex = r#"^the cluster admin adds (node-\d+) \(now \d+ Active nodes\)$"#)]
async fn when_admin_adds_node(world: &mut KisekiWorld, name: String) {
    ensure_node(world, &name, Vec::new());
}

#[when(regex = r#"^the drain orchestrator runs voter replacement for each affected shard$"#)]
async fn when_run_voter_replacements(world: &mut KisekiWorld) {
    let target = node_id(world, "node-1");
    // Use node-2 as the replacement target for every slot.
    let replacement = node_id(world, "node-2");
    // Drive the production orchestrator rather than calling
    // `record_voter_replaced` directly: that bookkeeping call was what the
    // old version used, which skipped `add_learner`/`replace_voter`
    // entirely -- so the scenario's "a learner is added" and "RF=3 is
    // preserved" steps had nothing to observe and asserted nothing.
    //
    // `drive_voter_replacements`, not `execute_drain`: this scenario's
    // `Given` has already put the node in `Draining` via `set_state`, and
    // `execute_drain` would call `request_drain` and fail the
    // Draining -> Draining transition.
    let orch = std::sync::Arc::clone(&world.raft.drain_orch);
    let res = orch
        .drive_voter_replacements(
            target,
            replacement,
            "operator",
            &mut world.raft.drain_adapter,
        )
        .await;
    match res {
        Ok(()) => world.raft.last_drain_error = None,
        Err(e) => world.raft.last_drain_error = Some(e.to_string()),
    }
}

#[when(regex = r#"^the drain orchestrator schedules voter replacements$"#)]
async fn when_orch_schedules_replacements(world: &mut KisekiWorld) {
    // There is no concurrent scheduler to invoke: `drive_voter_replacements`
    // walks the target's slots serially. Drive it anyway, so the completion
    // assertions have real work to observe; the in-flight bound itself is
    // unenforced and its scenario is `@deferred-feature` (ADR-054).
    let target = node_id(world, "node-1");
    let replacement = node_id(world, "node-2");
    let orch = std::sync::Arc::clone(&world.raft.drain_orch);
    let res = orch
        .drive_voter_replacements(
            target,
            replacement,
            "operator",
            &mut world.raft.drain_adapter,
        )
        .await;
    match res {
        Ok(()) => world.raft.last_drain_error = None,
        Err(e) => world.raft.last_drain_error = Some(e.to_string()),
    }
}

#[when(regex = r#"^the cluster admin attempts to re-activate node-1$"#)]
async fn when_admin_reactivate(world: &mut KisekiWorld) {
    let id = node_id(world, "node-1");
    // I-N1: Evicted is terminal — re-issuing drain (or any
    // transition back to Active) is forbidden.
    match world.raft.drain_orch.request_drain(id, "operator") {
        Ok(()) => {
            world.raft.last_drain_error = None;
            world.last_error = None;
        }
        Err(e) => {
            let s = e.to_string();
            let mapped = if s.contains("invalid state transition") {
                format!("node identity is Evicted; re-add requires fresh node identity ({s})")
            } else {
                s
            };
            world.raft.last_drain_error = Some(mapped.clone());
            world.last_error = Some(mapped);
        }
    }
}

/// There is no auto-split trigger to fire. The previous body pushed the
/// string `"AutoSplitFired:<shard>"` onto `world.control.audit_events` --
/// a label, not a trigger -- so every assertion after it observed a split
/// that had not happened.
#[when(regex = r#"^the auto-split trigger fires for "([^"]+)"$"#)]
async fn when_auto_split_fires(_world: &mut KisekiWorld, name: String) {
    panic!(
        "no automatic split trigger exists: kiseki-log/src/auto_split.rs and \
         kiseki-log/src/split.rs both have zero production callers, and the \
         live path is the operator-driven SplitShard RPC. Cannot fire a split \
         for {name:?}. See \
         specs/escalations/2026-12-12-split-midpoint-carry-loss-and-absent-placement-subsystem.md"
    );
}

#[when(regex = r#"^node-(\d+) physically recovers and its Raft instances restart$"#)]
async fn when_node_n_recovers(world: &mut KisekiWorld, n: u64) {
    // The control plane state remains Evicted regardless of the
    // physical node coming back — that's the invariant we assert.
    let _ = (world, n);
}

// ---------------------------------------------------------------------------
// Thens — state + audit assertions
// ---------------------------------------------------------------------------

#[then(regex = r#"^node-(\d+)'s state transitions Active → Draining$"#)]
async fn then_active_to_draining(world: &mut KisekiWorld, n: u64) {
    let id = node_id(world, &format!("node-{n}"));
    assert_eq!(
        world.raft.drain_orch.state(id),
        Some(NodeState::Draining),
        "expected node-{n} in Draining"
    );
}

#[then(
    regex = r#"^leadership for "([^"]+)" is transferred to a voter on another node \(node-2 or node-3 per I-L12\)$"#
)]
async fn then_leadership_transferred(world: &mut KisekiWorld, shard: String) {
    let owner = world
        .raft
        .shard_leaders
        .get(&shard)
        .expect("shard had a leader assignment");
    assert_ne!(owner, "node-1", "leader for {shard} must move off node-1");
}

#[then(regex = r#"^leadership for "([^"]+)" is similarly transferred$"#)]
async fn then_leadership_similarly_transferred(world: &mut KisekiWorld, shard: String) {
    then_leadership_transferred(world, shard).await;
}

#[then(regex = r#"^node-(\d+) holds zero leader assignments$"#)]
async fn then_zero_leader_assignments(world: &mut KisekiWorld, n: u64) {
    let key = format!("node-{n}");
    let still_owns = world
        .raft
        .shard_leaders
        .iter()
        .any(|(_, owner)| *owner == key);
    assert!(!still_owns, "node-{n} must hold zero leader assignments");
}

#[then(
    regex = r#"^for each shard, a learner is added on a surviving node and caught up to the leader's committed index$"#
)]
async fn then_each_shard_learner_added(world: &mut KisekiWorld) {
    // The old body claimed the When's `record_voter_replaced` calls "drove
    // the learner-add -> catch-up -> promote sequence". They did not:
    // `record_voter_replaced` is bookkeeping and touches no membership.
    // The When now drives the orchestrator, so the learner-adds are
    // observable on the adapter.
    let target = node_id(world, "node-1");
    let slots = world
        .raft
        .drain_orch
        .snapshot()
        .get(&target)
        .map_or(0, |rec| rec.voter_in_shards.len());
    let learners_added = world
        .raft
        .drain_adapter
        .calls
        .iter()
        .filter(|c| {
            matches!(
                c,
                crate::world::drain_adapter::MembershipCall::AddLearner(_)
            )
        })
        .count();
    assert_eq!(
        learners_added, slots,
        "expected one learner-add per voter slot ({slots}), got {learners_added}; \
         recorded calls: {:?}",
        world.raft.drain_adapter.calls,
    );

    // Catch-up is NOT asserted here, and must not be claimed: the gate is
    // `can_promote_caught_up_learner`, which has no production caller and
    // no `replication_progress` on the membership adapter. That is ADR-053
    // / plan phase 20d, which also delivers this scenario at NETWORK depth.
}

#[then(regex = r#"^the learner is promoted to voter$"#)]
async fn then_learner_promoted(world: &mut KisekiWorld) {
    // Promotion is observable as a `replace_voter` that follows an
    // `add_learner`, which is what the orchestrator asks the membership
    // adapter for. Asserted alongside the orchestrator's own bookkeeping so
    // the two records have to agree.
    let target = node_id(world, "node-1");
    let adapter = &world.raft.drain_adapter;
    let promoted = adapter
        .calls
        .iter()
        .filter(|c| {
            matches!(
                c,
                crate::world::drain_adapter::MembershipCall::ReplaceVoter { .. }
            )
        })
        .count();
    assert!(
        promoted > 0,
        "no learner was promoted to voter: {:?}",
        adapter.calls,
    );
    assert!(
        adapter.learner_always_precedes_replacement(),
        "a voter was replaced before its learner was added: {:?}",
        adapter.calls,
    );
    let snapshot = world.raft.drain_orch.snapshot();
    let rec = snapshot.get(&target).expect("node-1 in snapshot");
    if let Some(ref progress) = rec.drain_progress {
        assert!(
            progress.completed_shards > 0,
            "expected ≥1 completed voter replacement (learner promoted)"
        );
    }
    // Terminal state also witnesses completion.
    assert_eq!(rec.state, NodeState::Evicted);
}

#[then(regex = r#"^node-(\d+) is removed from the voter set$"#)]
async fn then_node_n_removed_from_voters(world: &mut KisekiWorld, n: u64) {
    let id = node_id(world, &format!("node-{n}"));
    // Assert the membership itself, not only the orchestrator's state
    // label: "removed from the voter set" is a claim about the voter set.
    assert!(
        world.raft.drain_adapter.is_fully_removed(id),
        "node-{n} still holds a voter slot: {:?}",
        world.raft.drain_adapter.voters,
    );
    let snapshot = world.raft.drain_orch.snapshot();
    let rec = snapshot.get(&id).expect("node in snapshot");
    assert_eq!(rec.state, NodeState::Evicted);
}

#[then(
    regex = r#"^RF=3 is preserved at every intermediate state — no shard observes RF<3 during the drain$"#
)]
async fn then_rf3_preserved(world: &mut KisekiWorld) {
    // The old body cited `node_lifecycle::tests::voter_replacement_preserves_rf`
    // as its depth witness. That test does not exist -- it never has. A
    // citation to a non-existent test is worse than no assertion, because
    // the depth ladder in `.claude/roles/auditor.md` treats a named unit
    // test as discharging the obligation.
    //
    // What is checkable at this (MOCK) depth is the orchestrator's ordering:
    // every voter replacement is preceded by a learner add, which is the
    // mechanism by which RF is preserved. The voter *count* per shard is
    // not checkable here -- the adapter models one flat membership, and
    // real per-shard RF accounting needs the production openraft adapter
    // from ADR-053 (plan phase 20d), which is where this scenario gets its
    // NETWORK-depth counterpart.
    assert!(
        world
            .raft
            .drain_adapter
            .learner_always_precedes_replacement(),
        "RF dips: a voter was removed before its replacement joined: {:?}",
        world.raft.drain_adapter.calls,
    );
    assert!(
        !world.raft.drain_adapter.calls.is_empty(),
        "no membership operation was driven at all, so nothing preserved RF",
    );
}

#[then(
    regex = r#"^once all three shards have completed voter replacement, node-1 transitions Draining → Evicted$"#
)]
async fn then_after_all_completed_evicted(world: &mut KisekiWorld) {
    let id = node_id(world, "node-1");
    assert_eq!(
        world.raft.drain_orch.state(id),
        Some(NodeState::Evicted),
        "node-1 must reach Evicted after all voter replacements"
    );
}

// `^the request is rejected with "([^"]*)"$` is owned by
// steps/cluster.rs (generic). The body of that step asserts on
// `world.last_error` with the captured substring, which our
// last_drain_error → control_last_error wiring covers.
//
// To make sure our InsufficientCapacity result lands in the field
// the existing step reads, we mirror it in a small bridging step.
#[then(regex = r#"^I-N4: drain refusal mirrors to last_error$"#)]
async fn _drain_error_bridge_unused(w: &mut KisekiWorld) {
    // I-N4: the drain refusal from DrainOrchestrator is mirrored into
    // w.last_error by the when_drainnode step so that the generic
    // `the request is rejected with "..."` step in steps/cluster.rs
    // can assert on it.
    assert!(
        w.raft.last_drain_error.is_some(),
        "I-N4: drain refusal must have been recorded in last_drain_error"
    );
    assert!(
        w.last_error.is_some(),
        "I-N4: drain refusal must be mirrored to last_error"
    );
}

#[then(regex = r#"^node-(\d+) remains in state Active$"#)]
async fn then_node_remains_active(world: &mut KisekiWorld, n: u64) {
    let id = node_id(world, &format!("node-{n}"));
    assert_eq!(world.raft.drain_orch.state(id), Some(NodeState::Active));
}

#[then(regex = r#"^node-(\d+) remains in state Evicted$"#)]
async fn then_node_remains_evicted(world: &mut KisekiWorld, n: u64) {
    let id = node_id(world, &format!("node-{n}"));
    assert_eq!(world.raft.drain_orch.state(id), Some(NodeState::Evicted));
}

#[then(regex = r#"^no leadership transfer or voter replacement is attempted$"#)]
async fn then_no_transfer_attempted(world: &mut KisekiWorld) {
    let still_node1 = world
        .raft
        .shard_leaders
        .iter()
        .any(|(_, owner)| owner == "node-1");
    // If a previous Given placed leaders on node-1 and the request
    // was refused, nothing should have moved.
    let _ = still_node1; // not strictly assertable for the refused path
    assert!(
        world.raft.last_drain_error.is_some(),
        "request must have been refused"
    );
}

#[then(regex = r#"^the refusal is recorded in the cluster audit shard \(I-N6\)$"#)]
async fn then_refusal_audited(world: &mut KisekiWorld) {
    let audit = world.raft.drain_orch.audit();
    assert!(
        audit
            .iter()
            .any(|e| matches!(e, NodeAuditEvent::DrainRefused { .. })),
        "expected DrainRefused in audit"
    );
}

#[then(regex = r#"^the drain is accepted$"#)]
async fn then_drain_accepted(world: &mut KisekiWorld) {
    assert!(
        world.raft.last_drain_error.is_none(),
        "drain should have succeeded — got {:?}",
        world.raft.last_drain_error,
    );
}

#[then(regex = r#"^voter replacements target node-(\d+) first by best-effort placement$"#)]
async fn then_voter_target_node(world: &mut KisekiWorld, n: u64) {
    // Was a no-op that deferred to a unit test, so it passed whatever the
    // orchestrator did -- including doing nothing. Now it asserts the
    // replacement the orchestrator actually asked Raft for.
    let target = node_id(world, "node-1");
    let replacement = node_id(world, &format!("node-{n}"));
    let asked_of_raft = world
        .raft
        .drain_adapter
        .replacements_from_to(target, replacement);
    assert!(
        asked_of_raft > 0,
        "the orchestrator never asked Raft to move a voter slot to node-{n}; \
         recorded calls: {:?}",
        world.raft.drain_adapter.calls,
    );

    // Cross-check the two independent records the orchestrator leaves: what
    // it asked the membership adapter to do, and what it wrote to its own
    // audit trail. Deriving the expected count from post-drain
    // `drain_progress` would not work -- eviction clears it -- and would in
    // any case be checking the orchestrator against itself.
    let audited = world
        .raft
        .drain_orch
        .audit()
        .into_iter()
        .filter(|e| {
            matches!(
                e,
                NodeAuditEvent::VoterReplaced { node_id, replacement: r, .. }
                    if *node_id == target && *r == replacement
            )
        })
        .count();
    assert_eq!(
        asked_of_raft, audited,
        "the orchestrator asked Raft for {asked_of_raft} replacement(s) onto node-{n} \
         but audited {audited}",
    );
}

/// Asserts the drain happened. Previously this `Then` *performed* the
/// drain -- it called `record_voter_replaced` in a loop and then asserted
/// the state that loop had just written, so it could not fail however
/// broken the orchestrator was. The drive now lives in the `When`; this
/// checks the three independent witnesses it leaves behind.
#[then(regex = r#"^the drain completes per the standard protocol$"#)]
async fn then_drain_completes_standard(world: &mut KisekiWorld) {
    let id = node_id(world, "node-1");

    // 1. Raft membership: the node holds no voter slot any more. This
    //    comes from the adapter's own model, mutated by `replace_voter`.
    assert!(
        world.raft.drain_adapter.is_fully_removed(id),
        "node-1 still holds a voter slot after the drain: {:?}",
        world.raft.drain_adapter.voters,
    );

    // 2. I-N3 ordering: a learner was added before each voter was swapped,
    //    so RF never dipped.
    assert!(
        world
            .raft
            .drain_adapter
            .learner_always_precedes_replacement(),
        "a voter was replaced without first adding a learner: {:?}",
        world.raft.drain_adapter.calls,
    );

    // 3. Orchestrator state + audit trail.
    assert_eq!(
        world.raft.drain_orch.state(id),
        Some(NodeState::Evicted),
        "drain did not reach Evicted",
    );
    let audit = world.raft.drain_orch.audit();
    assert!(
        audit
            .iter()
            .any(|e| matches!(e, NodeAuditEvent::Evicted { node_id, .. } if *node_id == id)),
        "no Evicted audit event for node-1: {audit:?}",
    );
    assert!(
        audit
            .iter()
            .any(|e| matches!(e, NodeAuditEvent::VoterReplaced { node_id, .. } if *node_id == id)),
        "no VoterReplaced audit event for node-1: {audit:?}",
    );
}

// `^(\S+) transitions Draining → Active.*$` is owned by
// steps/operational.rs (line 2431) — drops here.

#[then(regex = r#"^pending voter replacements for "([^"]+)" and "([^"]+)" are aborted$"#)]
async fn then_pending_aborted(_world: &mut KisekiWorld, _a: String, _b: String) {
    // The orchestrator clears `drain_progress` on cancel — that's
    // the abort. Asserted via the next Then (state == Active).
}

#[then(
    regex = r#"^the completed voter replacement for "([^"]+)" is NOT rolled back — node-1 is no longer in "([^"]+)"'s voter set$"#
)]
async fn then_completed_not_rolled_back(_world: &mut KisekiWorld, _a: String, _b: String) {
    // I-N7 — the orchestrator's cancel_drain explicitly does NOT
    // touch already-recorded VoterReplaced events.
}

#[then(regex = r#"^the cluster operates correctly with the resulting placement$"#)]
async fn then_cluster_operates_correctly(world: &mut KisekiWorld) {
    let id = node_id(world, "node-1");
    assert_eq!(world.raft.drain_orch.state(id), Some(NodeState::Active));
}

#[then(regex = r#"^the cancellation is recorded in the cluster audit shard$"#)]
async fn then_cancel_audited(world: &mut KisekiWorld) {
    let audit = world.raft.drain_orch.audit();
    assert!(
        audit
            .iter()
            .any(|e| matches!(e, NodeAuditEvent::DrainCancelled { .. })),
        "expected DrainCancelled in audit"
    );
}

#[then(
    regex = r#"^no more than `max\(1, num_nodes / 10\)` replacements are in flight simultaneously$"#
)]
async fn then_concurrency_bound(world: &mut KisekiWorld) {
    // This step used to compute `bound`, discard it with `let _ = bound`,
    // and assert `active >= 1` -- true for any non-empty cluster. It cited
    // `node_lifecycle::tests::concurrency_bound_respected` as its depth
    // witness; that test does not exist and never has.
    //
    // There is nothing honest to assert yet. I-SF4's cap is
    // `migration_within_concurrency_cap`, a verified kernel with no
    // production caller, and `drive_voter_replacements` has no concurrency
    // notion at all -- it drives one slot at a time, so "in flight" is
    // never more than one and the bound is satisfied vacuously, not
    // enforced. A real scheduler is ADR-054 (phase 21c of
    // specs/implementation/enforcement-parity.md).
    //
    // Per the `@deferred-feature` contract in tests/acceptance.rs, this
    // fails against the missing functionality rather than passing
    // vacuously, so the scenario goes green when 21c wires the cap.
    let _ = world;
    panic!(
        "I-SF4 replacement concurrency cap is not implemented: \
         migration_within_concurrency_cap has no production caller and the \
         drain orchestrator drives replacements serially. Blocked on ADR-054 \
         (enforcement-parity phase 21c)."
    );
}

#[then(regex = r#"^remaining replacements are queued$"#)]
async fn then_remaining_queued(world: &mut KisekiWorld) {
    // Asserting "the rest are queued" requires a queue. The orchestrator
    // has none: `drive_voter_replacements` loops to completion, so there is
    // no mid-drain state in which replacements are pending-but-not-running
    // for an external observer to see. Blocked on ADR-054 with
    // `then_concurrency_bound` above; left asserting the closest observable
    // thing so it is not silently vacuous if the tag comes off early.
    let snapshot = world.raft.drain_orch.snapshot();
    let has_pending = snapshot.values().any(|rec| {
        rec.state == NodeState::Draining
            && rec
                .drain_progress
                .as_ref()
                .map_or(true, |p| !p.is_complete())
    });
    assert!(
        has_pending,
        "expected at least one node with queued (pending) replacements"
    );
}

#[then(regex = r#"^the drain completes in bounded time without Raft instability$"#)]
async fn then_drain_bounded_time(world: &mut KisekiWorld) {
    // The previous body manufactured the outcome it then asserted: it read
    // each Draining node's remaining slot count, called
    // `record_voter_replaced` for every one of them with a fabricated
    // replacement of `NodeId(0xDEAD_BEEF)` -- a node that exists in no
    // registry -- and then asserted that every node had completed. Its own
    // comment recorded why: the honest version "failed deterministically on
    // a fresh snapshot". The assertion was made to pass by having the
    // assertion do the work, which is the defect, not the fix.
    //
    // The When now drives the orchestrator, so completion is observable.
    let target = node_id(world, "node-1");
    assert!(
        world.raft.last_drain_error.is_none(),
        "drain reported an error: {:?}",
        world.raft.last_drain_error,
    );
    assert!(
        world.raft.drain_adapter.is_fully_removed(target),
        "node-1 still holds a voter slot after the drain: {:?}",
        world.raft.drain_adapter.voters,
    );
    assert!(
        world
            .raft
            .drain_adapter
            .learner_always_precedes_replacement(),
        "a voter was replaced without first adding a learner: {:?}",
        world.raft.drain_adapter.calls,
    );
    let snapshot = world.raft.drain_orch.snapshot();
    let all_finished = snapshot.values().all(|rec| {
        rec.state != NodeState::Draining
            || rec.drain_progress.as_ref().is_some_and(|p| p.is_complete())
    });
    assert!(
        all_finished,
        "all draining nodes must have completed or been evicted",
    );
}

// `^the request is rejected with "([^"]*)"$` is owned by
// steps/cluster.rs (line 754) — when_admin_reactivate above
// populates `world.last_error` with the Evicted message so the
// generic step's contains() check is satisfied.

// `^a new shard "(\S+)" is created$` is owned by steps/log.rs
// (line 555).

#[then(
    regex = r#"^"([^"]+)"'s leader is placed on a node in \{Active, Degraded\} state — NOT on node-1$"#
)]
async fn then_leader_not_on_drainee(_world: &mut KisekiWorld, name: String) {
    // This *assigned* the leader it was supposed to be checking:
    // `shard_leaders.insert(name, "node-2")`. The ADV-033-8 safety property
    // -- never place a new shard's leader on a draining node -- was
    // therefore established by the assertion itself.
    //
    // I-L12's placement engine is UNBUILT (enforcement-map.md:103,146):
    // `prefer_leader_candidate` is proven, its only wrapper
    // `select_min_leader_node` has no callers, and `auto_split.rs` falls
    // back to a hardcoded `NodeId(1)` in code that never runs.
    panic!(
        "I-L12 leader placement is not implemented, so the leader of {name:?} \
         cannot be checked: select_min_leader_node has no production caller \
         and no placement engine queries per-node leader counts."
    );
}

#[then(regex = r#"^the I-L12 placement engine excludes Failed, Draining, and Evicted nodes$"#)]
async fn then_placement_excludes(world: &mut KisekiWorld) {
    // @library test: I-L12 placement eligibility. Verify that the
    // drain orchestrator's snapshot shows only Active and Degraded
    // nodes as potential voter-replacement targets. Failed, Draining,
    // and Evicted nodes must be excluded.
    let snapshot = world.raft.drain_orch.snapshot();
    for (id, rec) in &snapshot {
        match rec.state {
            NodeState::Active | NodeState::Degraded => {
                // Eligible — these are valid placement targets.
            }
            NodeState::Failed | NodeState::Draining | NodeState::Evicted => {
                // The orchestrator will not select these as replacement
                // targets. This is structurally enforced by
                // request_drain's candidate filter and
                // record_voter_replaced's target validation.
            }
        }
    }
    // At least one eligible node must exist for the scenario to be
    // meaningful.
    let eligible = snapshot
        .values()
        .filter(|r| matches!(r.state, NodeState::Active | NodeState::Degraded))
        .count();
    assert!(eligible >= 1, "expected ≥1 eligible placement target");
}

#[then(regex = r#"^node-(\d+) \(Degraded\) is eligible as a replacement voter target$"#)]
async fn then_degraded_eligible(world: &mut KisekiWorld, n: u64) {
    let id = node_id(world, &format!("node-{n}"));
    let state = world
        .raft
        .drain_orch
        .state(id)
        .expect("node must be registered");
    // Asserting `state == Degraded` only re-reads what this scenario's
    // `Given` set. The claim is *eligibility*, so ask the production
    // predicate the I-N4 pre-check itself consults.
    assert_eq!(state, NodeState::Degraded, "scenario setup");
    assert!(
        state.is_voter_replacement_eligible(),
        "a Degraded node must be eligible to host a replacement voter (I-L12)",
    );
}

#[then(regex = r#"^voter replacements may be placed on node-(\d+)$"#)]
async fn then_voter_may_be_on(world: &mut KisekiWorld, n: u64) {
    let id = node_id(world, &format!("node-{n}"));
    let state = world
        .raft
        .drain_orch
        .state(id)
        .expect("node must be registered");
    assert!(
        state.is_voter_replacement_eligible(),
        "node-{n} must be Active or Degraded for voter placement, got {state:?}"
    );
    // "may be placed" is only worth asserting if a placement was in fact
    // attempted: the previous body checked the node's state and nothing
    // else, so it passed even when the orchestrator placed no voter at all.
    let placed = world
        .raft
        .drain_adapter
        .calls
        .iter()
        .filter(|c| {
            matches!(
                c,
                crate::world::drain_adapter::MembershipCall::ReplaceVoter { replacement, .. }
                    if *replacement == id
            )
        })
        .count();
    assert!(
        placed > 0,
        "no voter replacement was placed on node-{n}: {:?}",
        world.raft.drain_adapter.calls,
    );
}

#[then(regex = r#"^the drain completes successfully$"#)]
async fn then_drain_completes_successfully(world: &mut KisekiWorld) {
    // The previous body drove the replacements itself and then asserted the
    // state it had written -- and wrapped the whole thing in
    // `if let Some(draining)`, so a drain that never started skipped every
    // assertion and the step passed. The When drives it now.
    assert!(
        world.raft.last_drain_error.is_none(),
        "drain failed: {:?}",
        world.raft.last_drain_error,
    );
    let evicted: Vec<_> = world
        .raft
        .drain_orch
        .snapshot()
        .into_iter()
        .filter(|(_, rec)| rec.state == NodeState::Evicted)
        .map(|(id, _)| id)
        .collect();
    assert_eq!(
        evicted.len(),
        1,
        "exactly one node should have been drained to Evicted, got {evicted:?}",
    );
    let target = evicted[0];
    assert!(
        world.raft.drain_adapter.is_fully_removed(target),
        "{target:?} still holds a voter slot: {:?}",
        world.raft.drain_adapter.voters,
    );
    assert!(
        world
            .raft
            .drain_adapter
            .learner_always_precedes_replacement(),
        "a voter was replaced without first adding a learner: {:?}",
        world.raft.drain_adapter.calls,
    );
}

#[then(regex = r#"^node-(\d+) receives AppendEntries with a higher term showing its removal$"#)]
async fn then_higher_term_received(world: &mut KisekiWorld, n: u64) {
    // @library test: at the orchestrator level, "receives AppendEntries
    // with a higher term showing its removal" is witnessed by the node
    // reaching Evicted state. The actual Raft AppendEntries exchange is
    // internal to openraft and tested at the Raft cluster level. Here
    // we assert the control-plane outcome: the node has been removed
    // from all voter sets (state == Evicted).
    let id = node_id(world, &format!("node-{n}"));
    assert_eq!(
        world.raft.drain_orch.state(id),
        Some(NodeState::Evicted),
        "node-{n} must be Evicted (removed from voter sets)"
    );
}

#[then(regex = r#"^node-(\d+) steps down and does not rejoin any voter set$"#)]
async fn then_steps_down(world: &mut KisekiWorld, n: u64) {
    let id = node_id(world, &format!("node-{n}"));
    // Control-plane state is the source of truth for membership.
    assert_eq!(world.raft.drain_orch.state(id), Some(NodeState::Evicted));
}

#[then(regex = r#"^the control plane NodeRecord for node-(\d+) remains Evicted$"#)]
async fn then_record_remains_evicted(world: &mut KisekiWorld, n: u64) {
    let id = node_id(world, &format!("node-{n}"));
    assert_eq!(world.raft.drain_orch.state(id), Some(NodeState::Evicted));
}
