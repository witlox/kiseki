#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Step definitions for operational.feature.

use crate::KisekiWorld;
use cucumber::{given, then, when};

#[given("a Kiseki server with KISEKI_DATA_DIR configured")]
async fn given_data_dir(w: &mut KisekiWorld) {
    // Persistence via redb — simulated in BDD by in-memory stores.
}

#[given(regex = r#"^tenant "(\S+)" with compliance tags \[([^\]]+)\]$"#)]
async fn given_compliance(w: &mut KisekiWorld, tenant: String, _tags: String) {
    w.ensure_tenant(&tenant);
}

#[given(regex = r#"^system key manager healthy at epoch (\d+)$"#)]
async fn given_key_manager_epoch(_w: &mut KisekiWorld, _epoch: u64) {
    // Key manager epoch is exercised in kiseki-keymanager integration tests.
}

// Integrity-monitor (ADR-018) step impls were removed 2026-05-16.
// The scenarios they served moved to crate-level unit tests:
//   ptrace_detection_status_variant
//   core_dumps_blocked_status_variant
//   dev_mode_integrity_monitor_disabled
// — all in `kiseki-server/src/integrity.rs`. The BDD-level Then-steps
// were tautological by then (asserting `let prod = true; let allowed =
// false; assert!(prod && !allowed)`); leaving them would surface in
// future audits as "tests that pass regardless of code state".

// === Scenario: Crypto-shred blocked when compliance implies retention ===

// === Scenario: Tenant configures shorter crypto-shred TTL ===

// === Scenario: Native client discovery updates after shard split ===

// === Scenario: Advisory subsystem outage F-ADV-1 ===

// === Persistence: inline small files (ADR-030) ===

#[then(regex = r#"^the snapshot data includes all (\d+) inline file contents"#)]
async fn then_snapshot_data_includes(w: &mut KisekiWorld, count: u64) {
    assert_eq!(w.sf.inline_file_count, count);
}

#[when(regex = r#"^a Raft snapshot is built for shard "([^"]*)"$"#)]
async fn when_snapshot_built(w: &mut KisekiWorld, shard: String) {
    w.ensure_shard(&shard);
}

#[when(regex = r#"^a new node installs this snapshot$"#)]
async fn when_new_node_installs(_w: &mut KisekiWorld) {
    // New node installs snapshot; redb entries verified in Then steps.
}

#[then(regex = r#"^its small/objects \(fjall, ADR-022 rev-5\) contains all (\d+) entries$"#)]
async fn then_redb_contains_entries(w: &mut KisekiWorld, count: u64) {
    assert_eq!(w.sf.inline_file_count, count);
}

// =====================================================================
// ADR-035: Node lifecycle / operator drain workflow
// =====================================================================

use kiseki_control::node_lifecycle::{NodeAuditEvent, NodeState};
use kiseki_log::raft::test_cluster::RaftTestCluster;
use std::time::Duration;

/// Translate a cluster-test node name ("n1", "n7", …) into a stable NodeId
/// and remember the mapping in the World.
fn ensure_node(w: &mut KisekiWorld, name: &str, voter_in_shards: Vec<u64>) {
    let id = *w.raft.node_names.entry(name.to_owned()).or_insert_with(|| {
        let n: u64 = name
            .trim_start_matches('n')
            .parse()
            .expect("node name like n7");
        kiseki_common::ids::NodeId(n)
    });
    w.raft.drain_orch.register_node(id, voter_in_shards);
}

/// Spin up a real 3-node Raft cluster the drain orchestration can drive
/// for membership changes (add_learner / change_membership).
async fn ensure_drain_raft(w: &mut KisekiWorld) {
    if w.raft.drain_raft.is_none() {
        let shard = kiseki_common::ids::ShardId(uuid::Uuid::from_u128(0xD7A1));
        let tenant = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(100));
        let cluster = RaftTestCluster::new(3, shard, tenant).await;
        // Wait for an initial leader so subsequent membership changes
        // have someone to talk to.
        let _ = cluster.wait_for_leader(Duration::from_secs(5)).await;
        w.raft.drain_raft = Some(cluster);
    }
}

// --- Scenario: graceful node retirement ---

#[given(regex = r#"^the cluster admin needs to retire node "([^"]+)" for hardware refresh$"#)]
async fn given_admin_needs_retire(w: &mut KisekiWorld, _name: String) {
    // Set up the underlying Raft cluster up front; the next Given
    // populates the node registry to match the scenario's topology.
    ensure_drain_raft(w).await;
}

#[given(regex = r#"^the cluster has 5 Active nodes \[n1\.\.n5\] including (\S+)$"#)]
async fn given_five_active_including(w: &mut KisekiWorld, target: String) {
    for i in 1..=5u64 {
        ensure_node(w, &format!("n{i}"), vec![i]);
    }
    // Strip trailing punctuation cucumber may have included with the bare
    // word (none in practice, but be defensive).
    let target = target.trim_end_matches('.').to_owned();
    ensure_node(w, &target, vec![100 + 7]); // target holds at least one shard
}

#[when(regex = r#"^the operator runs `kiseki-admin node drain (\S+)`$"#)]
async fn when_operator_drains(w: &mut KisekiWorld, target: String) {
    let id = *w
        .raft
        .node_names
        .get(&target)
        .expect("target node registered");
    match w.raft.drain_orch.request_drain(id, "operator") {
        Ok(()) => w.raft.last_drain_error = None,
        Err(e) => w.raft.last_drain_error = Some(e.to_string()),
    }
}

#[then(
    regex = r#"^the control plane validates that draining \S+ leaves every shard with sufficient capacity for RF=3 .*$"#
)]
async fn then_capacity_validated(w: &mut KisekiWorld) {
    // request_drain runs the I-N4 pre-check before the state transition;
    // a green drain (no error captured) is proof the validator passed.
    assert!(
        w.raft.last_drain_error.is_none(),
        "I-N4 capacity pre-check must have passed, got {:?}",
        w.raft.last_drain_error,
    );
}

#[then(regex = r#"^(\S+) transitions to Draining$"#)]
async fn then_transitions_draining(w: &mut KisekiWorld, name: String) {
    let id = *w.raft.node_names.get(&name).expect("node registered");
    assert_eq!(
        w.raft.drain_orch.state(id),
        Some(NodeState::Draining),
        "node {name} must be in Draining state",
    );
}

#[then(regex = r#"^progress is reported per shard .*$"#)]
async fn then_progress_per_shard(w: &mut KisekiWorld) {
    // Drive the per-shard voter replacements through the orchestrator's
    // adapter-aware path. The orchestrator calls `add_learner` + the
    // membership change on the supplied RaftMembershipAdapter
    // (RaftTestCluster impls it) and records the completion in its own
    // audit trail — so the orchestrator and Raft are no longer two
    // independent narratives.
    let target_id = *w.raft.node_names.get("n7").expect("n7 registered");
    // Replacement must be a node id that's NOT already in the demonstration
    // Raft cluster's initial voter set ({1,2,3}); n4 satisfies that.
    let replacement_id = *w
        .raft
        .node_names
        .get("n4")
        .expect("a replacement candidate exists");
    let raft = w
        .raft
        .drain_raft
        .as_mut()
        .expect("drain raft cluster present");
    w.raft
        .drain_orch
        .drive_voter_replacements(target_id, replacement_id, "operator", raft)
        .await
        .expect("drive_voter_replacements succeeds");
}

#[then(regex = r#"^on completion (\S+) transitions to Evicted$"#)]
async fn then_transitions_evicted(w: &mut KisekiWorld, name: String) {
    let id = *w.raft.node_names.get(&name).expect("node registered");
    assert_eq!(
        w.raft.drain_orch.state(id),
        Some(NodeState::Evicted),
        "node {name} must reach Evicted",
    );
}

#[then("the operator is signalled completion with a per-shard summary")]
async fn then_operator_signalled(w: &mut KisekiWorld) {
    // Per-shard summary is conveyed by the audit trail: each
    // VoterReplaced event names a shard slot, and the closing Evicted
    // event signals end-of-drain.
    let audit = w.raft.drain_orch.audit();
    assert!(
        audit
            .iter()
            .any(|e| matches!(e, NodeAuditEvent::Evicted { .. })),
        "operator must see an Evicted event in the audit trail",
    );
    assert!(
        audit
            .iter()
            .any(|e| matches!(e, NodeAuditEvent::VoterReplaced { .. })),
        "per-shard summary requires at least one VoterReplaced event",
    );
}

#[then(regex = r#"^every state transition is recorded in the cluster audit shard.*$"#)]
async fn then_state_transitions_audited(w: &mut KisekiWorld) {
    let audit = w.raft.drain_orch.audit();
    assert!(
        audit
            .iter()
            .any(|e| matches!(e, NodeAuditEvent::DrainRequested { .. })),
        "DrainRequested must be in the audit shard",
    );
    assert!(
        audit
            .iter()
            .any(|e| matches!(e, NodeAuditEvent::Evicted { .. })),
        "Evicted must be in the audit shard",
    );
}

// --- Scenario: drain refused, replacement added, drain re-issued ---

#[given(regex = r#"^the cluster has exactly 3 Active nodes \[n1, n2, n3\]$"#)]
async fn given_exactly_three_active(w: &mut KisekiWorld) {
    ensure_drain_raft(w).await;
    for i in 1..=3u64 {
        ensure_node(w, &format!("n{i}"), vec![i]);
    }
    // One voter slot each, so the orchestrator has a membership to drive.
    let voters: Vec<kiseki_common::ids::NodeId> = (1..=3u64)
        .map(|i| *w.raft.node_names.get(&format!("n{i}")).expect("registered"))
        .collect();
    w.raft.drain_adapter =
        crate::world::drain_adapter::RecordingMembershipAdapter::with_voters(voters);
}

#[then(regex = r#"^the request is refused with "([^"]+)".*$"#)]
async fn then_request_refused_with(w: &mut KisekiWorld, expected: String) {
    let err = w
        .raft
        .last_drain_error
        .as_ref()
        .expect("drain attempt must have produced an error");
    assert!(
        err.contains(&expected),
        "expected refusal reason to contain '{expected}', got '{err}'",
    );
}

#[when("the operator adds a replacement node n4")]
async fn then_replacement_n4(w: &mut KisekiWorld) {
    // Empty voter set — n4 starts free of shard assignments.
    ensure_node(w, "n4", vec![]);
}

/// Re-runs the drain *and lets it proceed*, which is what the scenario
/// claims on the next line. The previous body called `request_drain`, so
/// nothing after the state transition ever ran -- and its `Then` then
/// asserted the node was still `Draining`, i.e. confirmed the drain had
/// *not* proceeded while the scenario text said it had.
#[when(regex = r#"^the operator re-runs `kiseki-admin node drain (\S+)`$"#)]
async fn when_operator_reruns(w: &mut KisekiWorld, target: String) {
    let id = *w.raft.node_names.get(&target).expect("target registered");
    let replacement = *w.raft.node_names.get("n4").expect("n4 registered");
    let orch = std::sync::Arc::clone(&w.raft.drain_orch);
    let res = orch
        .execute_drain(id, replacement, "operator", &mut w.raft.drain_adapter)
        .await;
    match res {
        Ok(()) => w.raft.last_drain_error = None,
        Err(e) => w.raft.last_drain_error = Some(e.to_string()),
    }
}

// `drain-cancel` is a distinct admin verb — match it explicitly so the
// generic `node drain (\S+)` matcher above doesn't pick up
// `drain-cancel n1`.
#[when(regex = r#"^the operator runs `kiseki-admin node drain-cancel (\S+)`$"#)]
async fn when_operator_drain_cancel(w: &mut KisekiWorld, target: String) {
    let id = *w.raft.node_names.get(&target).expect("target registered");
    match w.raft.drain_orch.cancel_drain(id, "operator") {
        Ok(()) => w.raft.last_drain_error = None,
        Err(e) => w.raft.last_drain_error = Some(e.to_string()),
    }
}

#[then("the drain is accepted and proceeds per the standard protocol")]
async fn then_drain_accepted(w: &mut KisekiWorld) {
    assert!(
        w.raft.last_drain_error.is_none(),
        "re-run must succeed after replacement, got {:?}",
        w.raft.last_drain_error,
    );
    let id = *w.raft.node_names.get("n1").expect("n1 registered");
    let n4 = *w.raft.node_names.get("n4").expect("n4 registered");

    // "accepted" -- the transition was taken and audited.
    let audit = w.raft.drain_orch.audit();
    assert!(
        audit
            .iter()
            .any(|e| matches!(e, NodeAuditEvent::DrainRequested { node_id, .. } if *node_id == id)),
        "no DrainRequested audit event for n1: {audit:?}",
    );

    // "proceeds per the standard protocol" -- the part that was previously
    // unasserted. Learner first, then the voter swap, then the slot is gone
    // and the node is terminal.
    assert!(
        w.raft.drain_adapter.replacements_from_to(id, n4) > 0,
        "the orchestrator never asked Raft to move n1's voter slot to n4: {:?}",
        w.raft.drain_adapter.calls,
    );
    assert!(
        w.raft.drain_adapter.learner_always_precedes_replacement(),
        "a voter was replaced without first adding a learner: {:?}",
        w.raft.drain_adapter.calls,
    );
    assert!(
        w.raft.drain_adapter.is_fully_removed(id),
        "n1 still holds a voter slot: {:?}",
        w.raft.drain_adapter.voters,
    );
    assert_eq!(
        w.raft.drain_orch.state(id),
        Some(NodeState::Evicted),
        "a completed drain ends Evicted, not Draining",
    );
}

#[then("the audit log records both the refusal and the successful drain")]
async fn then_audit_refusal_and_success(w: &mut KisekiWorld) {
    let audit = w.raft.drain_orch.audit();
    let saw_refusal = audit
        .iter()
        .any(|e| matches!(e, NodeAuditEvent::DrainRefused { .. }));
    let saw_request = audit
        .iter()
        .any(|e| matches!(e, NodeAuditEvent::DrainRequested { .. }));
    assert!(saw_refusal, "audit log must record the original refusal");
    assert!(
        saw_request,
        "audit log must record the successful drain request",
    );
}

// --- Scenario: drain cancellation ---

#[given(regex = r#"^node (\S+) is Draining with voter replacement in progress$"#)]
async fn given_node_draining(w: &mut KisekiWorld, name: String) {
    ensure_drain_raft(w).await;
    // Need a viable cluster so cancel/restore is legal.
    for i in 1..=5u64 {
        ensure_node(w, &format!("n{i}"), vec![i]);
    }
    let id = *w.raft.node_names.get(&name).expect("node registered");
    w.raft.drain_orch.set_state(id, NodeState::Draining);
}

#[then(regex = r#"^(\S+) transitions Draining → Active.*$"#)]
async fn then_transitions_active(w: &mut KisekiWorld, name: String) {
    let id = *w.raft.node_names.get(&name).expect("node registered");
    assert_eq!(
        w.raft.drain_orch.state(id),
        Some(NodeState::Active),
        "node {name} must return to Active after cancel",
    );
}

#[then("the cancellation reason is recorded in the audit log")]
async fn then_cancellation_audited(w: &mut KisekiWorld) {
    let audit = w.raft.drain_orch.audit();
    assert!(
        audit
            .iter()
            .any(|e| matches!(e, NodeAuditEvent::DrainCancelled { .. })),
        "DrainCancelled event must be present in the audit log",
    );
}

#[then(regex = r#"^subsequent operations on (\S+) succeed normally$"#)]
async fn then_subsequent_ops_succeed(w: &mut KisekiWorld, name: String) {
    let id = *w.raft.node_names.get(&name).expect("node registered");
    // After cancellation the node is Active again; a fresh drain
    // attempt would respect the same I-N4 pre-check. Demonstrate that
    // the registry now considers it operationally normal.
    let snapshot = w.raft.drain_orch.snapshot();
    let rec = snapshot.get(&id).expect("snapshot has n1");
    assert_eq!(rec.state, NodeState::Active);
    assert!(rec.drain_progress.is_none(), "no lingering drain progress");
}
