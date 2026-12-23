#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Steps for `@integration @multi-node @shard-mgmt` scenarios — admin
//! gRPC SplitShard / MergeShards driven against a real spawned 3-node
//! cluster. Closes the @library→@integration fidelity gap for the
//! shard lifecycle path that the gate-2 audit flagged.
//!
//! These scenarios exercise:
//!   * `StorageAdminService.SplitShard` / `MergeShards` over the
//!     plaintext data port (no mTLS in the standard 3-node singleton)
//!   * `RaftShardStore::split_shard` / `merge_shards` against the
//!     multiplexed Raft transport (ADR-041) — the source shard's
//!     state mutations replicate via consensus to all 3 nodes
//!   * Multi-node consistency: `GetShard` for the bootstrap shard
//!     succeeds on every node both before and after the operation,
//!     so the source-side range tightening and state reset never
//!     loses the bootstrap shard from any replica.

use cucumber::{given, then, when};
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient;
use tonic::transport::{Channel, Endpoint};

use crate::steps::cluster_harness::acquire_cluster_enospc;
use crate::steps::multi_node::cluster;
use crate::KisekiWorld;

/// The bootstrap shard id matches what `runtime::run_main` installs:
/// `Uuid::from_u128(1)`. Every multi-node node creates this same
/// shard at startup, so it is the canonical target for the `@shard-mgmt`
/// scenarios (no extra setup needed).
fn bootstrap_shard_id_string() -> String {
    uuid::Uuid::from_u128(1).to_string()
}

/// Build a plaintext gRPC channel to a node at `port` (where
/// StorageAdminService is mounted). The standard 3-node harness boots
/// without mTLS, so http:// / no-tls is correct here.
async fn admin_client_for_port(port: u16) -> StorageAdminServiceClient<Channel> {
    let url = format!("http://127.0.0.1:{port}");
    let endpoint = Endpoint::from_shared(url.clone()).expect("admin gRPC endpoint");
    let channel = endpoint
        .connect()
        .await
        .unwrap_or_else(|e| panic!("connect to admin gRPC at {url}: {e}"));
    StorageAdminServiceClient::new(channel)
}

/// Snapshot the (node_id, grpc_data port) pairs without holding the
/// cluster borrow across `await` points.
fn snapshot_admin_ports(w: &KisekiWorld) -> Vec<(u64, u16)> {
    let g = cluster(w);
    g.nodes().map(|n| (n.node_id, n.ports.grpc_data)).collect()
}

fn node1_admin_port(w: &KisekiWorld) -> u16 {
    cluster(w).node(1).ports.grpc_data
}

// ---------------------------------------------------------------------------
// Phase 24 step 0 (split escalation, option 1): a split must not depend on
// the control-plane leader also leading the source shard.
// ---------------------------------------------------------------------------

#[given("a 7-node kiseki cluster of its own for draining")]
async fn given_drain_cluster(w: &mut KisekiWorld) {
    let cluster_arc = crate::steps::cluster_harness::acquire_cluster_6_drain()
        .await
        .expect("failed to start the drain 7-node cluster");
    let guard = cluster_arc.lock_owned().await;
    assert!(
        guard.leader_id().await.is_some(),
        "drain cluster has no leader"
    );
    w.cluster.cluster_guard = Some(guard);
    w.cluster.bucket = Some("default".to_owned());
}

#[given("a 7-node kiseki cluster of its own whose drains time out at once")]
async fn given_drain_abort_cluster(w: &mut KisekiWorld) {
    let cluster_arc = crate::steps::cluster_harness::acquire_cluster_6_drain_abort()
        .await
        .expect("failed to start the drain-abort 7-node cluster");
    let guard = cluster_arc.lock_owned().await;
    assert!(
        guard.leader_id().await.is_some(),
        "drain-abort cluster has no leader"
    );
    w.cluster.cluster_guard = Some(guard);
    w.cluster.bucket = Some("default".to_owned());
}

/// ADR-035 amendment: a drain past its bound is aborted, not completed:
/// the node leaves the drain list without having been evicted.
#[then(regex = r"^the drain of node-(\d+) is aborted without eviction$")]
async fn then_drain_aborted(w: &mut KisekiWorld, node_id: u64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let listed = {
            let guard = cluster(w);
            get_json(guard.node(1), "admin/drains").await
        };
        let entry = listed
            .get("drains")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .find(|d| d.get("node_id").and_then(serde_json::Value::as_u64) == Some(node_id))
            .cloned();
        match entry {
            None => return,
            Some(d) => assert_ne!(
                d.get("state").and_then(serde_json::Value::as_str),
                Some("Evicted"),
                "the drain completed instead of being aborted: {listed}"
            ),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "drain of node-{node_id} not aborted within 30s: {listed}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

#[given("a 3-node kiseki cluster of its own for split routing")]
async fn given_split_routing_cluster(w: &mut KisekiWorld) {
    let cluster_arc = crate::steps::cluster_harness::acquire_cluster_3_split_routing()
        .await
        .expect("failed to start the split-routing 3-node cluster");
    let guard = cluster_arc.lock_owned().await;
    assert!(
        guard.leader_id().await.is_some(),
        "split-routing cluster has no leader"
    );
    w.cluster.cluster_guard = Some(guard);
    w.cluster.bucket = Some("default".to_owned());
}

async fn get_json(
    node: &crate::steps::cluster_harness::NodeHandle,
    path: &str,
) -> serde_json::Value {
    let url = node.admin_url(path);
    node.http
        .get(&url)
        .send()
        .await
        .unwrap_or_else(|e| panic!("GET {url}: {e}"))
        .json()
        .await
        .unwrap_or_else(|e| panic!("GET {url}: not JSON: {e}"))
}

#[given("the bootstrap shard's leadership is moved off the control-plane leader")]
async fn given_bootstrap_leader_moved(w: &mut KisekiWorld) {
    let shard = bootstrap_shard_id_string();
    let guard = cluster(w);
    let shard_leader =
        |v: serde_json::Value| v.get("leader_id").and_then(serde_json::Value::as_u64);
    // Node-1 may not know either leader yet when the cluster was just
    // acquired: wait for both instead of reading once. Tier 2 run 14
    // (49876829516) failed on that single read ("no control-plane leader").
    let known_by = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let (control, current) = loop {
        let ctl = get_json(guard.node(1), "admin/test/control/leader")
            .await
            .get("leader_id")
            .and_then(serde_json::Value::as_u64);
        let shd =
            shard_leader(get_json(guard.node(1), &format!("cluster/shards/{shard}/leader")).await);
        if let (Some(c), Some(s)) = (ctl, shd) {
            break (c, s);
        }
        assert!(
            std::time::Instant::now() < known_by,
            "node-1 reports no leader within 30s (control {ctl:?}, bootstrap shard {shd:?})"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    };
    let target = (1..=3)
        .find(|id| *id != control)
        .expect("a non-control node");
    if current == control {
        let node = guard.node(current);
        let url = node.admin_url(&format!(
            "admin/test/shard/{shard}/transfer-leader/{target}"
        ));
        let resp = node
            .http
            .post(&url)
            .send()
            .await
            .unwrap_or_else(|e| panic!("POST {url}: {e}"));
        assert!(
            resp.status().is_success(),
            "transfer-leader {url}: {}: {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let now =
            shard_leader(get_json(guard.node(1), &format!("cluster/shards/{shard}/leader")).await);
        let ctl = get_json(guard.node(1), "admin/test/control/leader")
            .await
            .get("leader_id")
            .and_then(serde_json::Value::as_u64);
        if let (Some(s), Some(c)) = (now, ctl) {
            if s != c {
                return;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "could not separate the bootstrap shard's leader from the control-plane \
             leader within 15s (shard {now:?}, control {ctl:?})"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

#[when("the admin calls SplitShard for the bootstrap shard via node-1 admin gRPC")]
async fn when_admin_split_bootstrap(w: &mut KisekiWorld) {
    let shard_id = bootstrap_shard_id_string();
    // node-1 is the bootstrap node and the convention initial leader;
    // SplitShard mutations run via the source's Raft group so the
    // call should land on the leader to avoid a no-leader retry.
    let port = node1_admin_port(w);
    let mut client = admin_client_for_port(port).await;
    let resp = client
        .split_shard(pb::SplitShardRequest {
            shard_id: shard_id.clone(),
            // Empty pivot_key = engine picks midpoint (the multi-node
            // RaftShardStore::split_shard always computes its own
            // midpoint from the source shard's range).
            pivot_key: String::new(),
        })
        .await;
    match resp {
        Ok(r) => {
            let inner = r.into_inner();
            w.cluster
                .name_index_state
                .insert("split_left_shard_id".into(), inner.left_shard_id.clone());
            w.cluster
                .name_index_state
                .insert("split_right_shard_id".into(), inner.right_shard_id.clone());
            w.last_error = None;
        }
        Err(s) => {
            let msg = format!(
                "SplitShard via node-1 admin gRPC failed: {:?}: {}",
                s.code(),
                s.message()
            );
            w.last_error = Some(msg.clone());
            panic!("{msg}");
        }
    }
}

/// Fetch one shard's `AdminShardInfo` through node-1's admin gRPC.
async fn get_shard_info(w: &mut KisekiWorld, shard_id: &str) -> pb::AdminShardInfo {
    let port = node1_admin_port(w);
    let mut client = admin_client_for_port(port).await;
    client
        .get_shard(pb::GetShardRequest {
            shard_id: shard_id.to_owned(),
        })
        .await
        .unwrap_or_else(|s| {
            panic!(
                "GetShard({shard_id}) via node-1 admin gRPC failed: {:?}: {}",
                s.code(),
                s.message()
            )
        })
        .into_inner()
}

fn split_id(w: &KisekiWorld, key: &str) -> String {
    w.cluster
        .name_index_state
        .get(key)
        .cloned()
        .unwrap_or_else(|| panic!("{key} missing — the SplitShard step must run first"))
}

/// Enumeration: before the `ListShards` rewrite, this handler returned the
/// bootstrap shard and nothing else, so a shard produced by `SplitShard`
/// on this very service was invisible to every admin client.
#[then("ListShards via node-1 admin gRPC reports both halves of the split")]
async fn then_list_shards_reports_both_halves(w: &mut KisekiWorld) {
    let left = split_id(w, "split_left_shard_id");
    let right = split_id(w, "split_right_shard_id");

    let port = node1_admin_port(w);
    let mut client = admin_client_for_port(port).await;
    let listed: Vec<String> = client
        .list_shards(pb::ListShardsRequest {
            tenant_id: String::new(),
        })
        .await
        .expect("ListShards via node-1 admin gRPC")
        .into_inner()
        .shards
        .into_iter()
        .map(|s| s.shard_id)
        .collect();

    assert!(
        listed.contains(&left),
        "ListShards omitted the source shard {left}; got {listed:?}"
    );
    assert!(
        listed.contains(&right),
        "ListShards omitted the shard the split created ({right}) — enumeration \
         is still pinned to the bootstrap shard; got {listed:?}"
    );
}

/// The multi-node split boundary must be the true 256-bit midpoint.
///
/// This is the only coverage for `RaftShardStore::split_shard`'s midpoint —
/// the path a real cluster takes. The per-byte form it replaced
/// (`start[i]/2 + end[i]/2`) drops the carry between bytes; the oracle here
/// is the Anneal-verified `compute_midpoint`, and the assertion that the
/// observed boundary differs from the per-byte value is what proves this
/// fixture can tell the two apart at all rather than passing vacuously.
#[then(
    "the split boundary GetShard reports is the full-width 256-bit midpoint, not the per-byte average"
)]
async fn then_split_boundary_is_full_width_midpoint(w: &mut KisekiWorld) {
    let left_id = split_id(w, "split_left_shard_id");
    let right_id = split_id(w, "split_right_shard_id");
    let right = get_shard_info(w, &right_id).await;
    // The source's tightened range is a Raft write on the *source* shard's
    // group, committed by whichever node served SplitShard (node-1 forwards
    // to the control-plane leader). node-1 reads its own state machine, so
    // as a follower it may not have applied the tightening yet: Tier 2
    // caught it reporting the pre-split end (2026-12-13, 2026-12-15). No
    // spec requires an admin read on a follower to be fresh -- I-L15 makes
    // the control-plane map, not this copy, the routing authority -- so
    // wait for node-1 to converge, bounded, and assert on what it then
    // reports. If it never converges the adjacency assertion below fires.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let left = loop {
        let info = get_shard_info(w, &left_id).await;
        if info.range_end == right.range_start || std::time::Instant::now() >= deadline {
            break info;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };

    let to32 = |v: &Vec<u8>, what: &str| -> [u8; 32] {
        <[u8; 32]>::try_from(v.as_slice())
            .unwrap_or_else(|_| panic!("{what} must be 32 bytes, got {}", v.len()))
    };
    let l_start = to32(&left.range_start, "left range_start");
    let l_end = to32(&left.range_end, "left range_end");
    let r_start = to32(&right.range_start, "right range_start");
    let r_end = to32(&right.range_end, "right range_end");

    // The halves must tile the original range with no gap or overlap.
    assert_eq!(
        l_end,
        r_start,
        "halves must be adjacent: left ends {:?}, right starts {:?}",
        &l_end[..4],
        &r_start[..4]
    );

    // The source must still be able to serve keys. Under the per-byte form
    // a sufficiently narrow range left this empty.
    assert!(
        l_start < l_end,
        "source shard left with an empty range [{:?}, {:?})",
        &l_start[..4],
        &l_end[..4]
    );

    // Oracle: the verified full-width midpoint of the original range.
    let expected = kiseki_log::auto_split::compute_midpoint(&l_start, &r_end)
        .expect("the bootstrap range must have an interior point");

    // And the value the defect would have produced.
    let mut per_byte = [0u8; 32];
    for (i, b) in per_byte.iter_mut().enumerate() {
        *b = l_start[i] / 2 + r_end[i] / 2;
    }

    // If these coincide the fixture cannot discriminate, and a pass would
    // mean nothing — say so rather than reporting a green.
    assert_ne!(
        expected,
        per_byte,
        "this bootstrap range ({:?}..{:?}) makes the correct and per-byte \
         midpoints identical, so this scenario cannot detect the defect",
        &l_start[..4],
        &r_end[..4]
    );

    assert_eq!(
        r_start,
        expected,
        "split boundary is not the full-width midpoint. observed {:?}, \
         expected {:?}, per-byte-defect value {:?}",
        &r_start[..6],
        &expected[..6],
        &per_byte[..6]
    );
}

#[then("the SplitShard response carries a non-empty right_shard_id distinct from the left")]
async fn then_split_response_has_right(w: &mut KisekiWorld) {
    let left = w
        .cluster
        .name_index_state
        .get("split_left_shard_id")
        .cloned()
        .expect("SplitShard step must run first");
    let right = w
        .cluster
        .name_index_state
        .get("split_right_shard_id")
        .cloned()
        .expect("SplitShard step must run first");
    assert!(
        !right.is_empty(),
        "SplitShard returned empty right_shard_id",
    );
    assert_ne!(
        left, right,
        "SplitShard left and right shard ids must differ",
    );
    // Sanity: the left should be the original bootstrap shard (the
    // proto convention is that the original keeps the lower half).
    assert_eq!(
        left,
        bootstrap_shard_id_string(),
        "SplitShard left_shard_id should be the original bootstrap shard",
    );
}

#[then("the bootstrap shard remains queryable on every node")]
async fn then_bootstrap_queryable_on_every_node(w: &mut KisekiWorld) {
    let shard_id = bootstrap_shard_id_string();
    let ports = snapshot_admin_ports(w);
    for (node_id, port) in ports {
        let mut client = admin_client_for_port(port).await;
        let resp = client
            .get_shard(pb::GetShardRequest {
                shard_id: shard_id.clone(),
            })
            .await;
        match resp {
            Ok(r) => {
                let info = r.into_inner();
                assert_eq!(
                    info.shard_id, shard_id,
                    "node-{node_id}: GetShard returned wrong shard_id",
                );
            }
            Err(s) => panic!(
                "node-{node_id}: GetShard for bootstrap shard failed: {:?}: {}",
                s.code(),
                s.message()
            ),
        }
    }
}

#[when("the admin asks MergeShards to merge the right back into the left via node-1 admin gRPC")]
async fn when_admin_merge_back(w: &mut KisekiWorld) {
    let left = w
        .cluster
        .name_index_state
        .get("split_left_shard_id")
        .cloned()
        .expect("SplitShard step must run before MergeShards");
    let right = w
        .cluster
        .name_index_state
        .get("split_right_shard_id")
        .cloned()
        .expect("SplitShard step must run before MergeShards");
    let port = node1_admin_port(w);
    let mut client = admin_client_for_port(port).await;
    let resp = client
        .merge_shards(pb::MergeShardsRequest {
            left_shard_id: left.clone(),
            right_shard_id: right.clone(),
        })
        .await;
    // Record the outcome either way; the Then step judges it.
    w.last_error = match resp {
        Ok(r) => {
            w.cluster.name_index_state.insert(
                "merged_shard_id".into(),
                r.into_inner().merged_shard_id.clone(),
            );
            None
        }
        Err(s) => Some(format!("{:?}: {}", s.code(), s.message())),
    };
}

#[then("MergeShards is refused with FAILED_PRECONDITION naming the unbuilt copy and retire phases")]
async fn then_merge_refused(w: &mut KisekiWorld) {
    let err = w.last_error.clone().unwrap_or_else(|| {
        panic!(
            "GH #338: MergeShards reported success (merged_shard_id {:?}) \
             though its copy and retire phases are not wired",
            w.cluster.name_index_state.get("merged_shard_id")
        )
    });
    assert!(
        err.starts_with("FailedPrecondition:"),
        "MergeShards must refuse with FAILED_PRECONDITION, got {err}"
    );
    assert!(
        err.contains("copy") && err.contains("retire"),
        "the refusal must name the unbuilt copy and retire phases: {err}"
    );
}

#[when(regex = r"^the operator requests a drain of node-(\d+) via node-1's admin HTTP API$")]
async fn when_operator_requests_drain(w: &mut KisekiWorld, node_id: u64) {
    let guard = cluster(w);
    let node = guard.node(1);
    let url = node.admin_url("admin/drains");
    let resp = node
        .http
        .post(&url)
        .json(&serde_json::json!({"node_id": node_id, "admin": "ops"}))
        .send()
        .await
        .unwrap_or_else(|e| panic!("POST {url}: {e}"));
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    // Record the outcome either way; the Then step judges it.
    w.last_error = Some(format!("{status} {body}"));
}

/// I-N4: the drain is refused at submission. `RF` is the larger of the
/// voter count and the chunk placement width (6 under EC 4+2, D28k).
#[then(regex = r"^the drain is refused for insufficient capacity to maintain RF=(\d+)$")]
async fn then_drain_refused_capacity(w: &mut KisekiWorld, rf: u32) {
    let got = w
        .last_error
        .clone()
        .expect("drain request step must run first");
    assert!(
        got.starts_with("409 ")
            && got.contains(&format!("insufficient capacity to maintain RF={rf}")),
        "I-N4: the drain must be refused below RF={rf}, got {got}"
    );
}

/// I-N6: every node's audit log, joined, records each of `want` (a
/// description fragment) for this node. Lifecycle events are written by
/// the node that took the request or, for eviction and abort, by the
/// control-plane leader, so no single node holds them all.
async fn assert_lifecycle_audited(w: &KisekiWorld, want: &[String]) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let mut descs: Vec<String> = Vec::new();
        {
            let guard = cluster(w);
            for n in guard.running_nodes() {
                for e in audit_events_on_node(n).await {
                    if let Some(d) = e.get("description").and_then(serde_json::Value::as_str) {
                        descs.push(d.to_owned());
                    }
                }
            }
        }
        let missing: Vec<&String> = want
            .iter()
            .filter(|f| !descs.iter().any(|d| d.contains(f.as_str())))
            .collect();
        if missing.is_empty() {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "I-N6: no audit event records {missing:?}; node lifecycle events seen: {:?}",
            descs
                .iter()
                .filter(|d| d.starts_with("node "))
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// ADR-057 gate 1, finding 3: the drain steps claim `"admin": "ops"` in
/// the request body; that claim must never become a record's actor.
#[then(regex = r#"^no lifecycle audit record names the claimed operator "([^"]+)" as its actor$"#)]
async fn then_claimed_operator_not_actor(w: &mut KisekiWorld, claimed: String) {
    let guard = cluster(w);
    for n in guard.running_nodes() {
        for e in audit_events_on_node(n).await {
            let desc = e
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if desc.starts_with("node ") {
                assert_ne!(
                    e.get("actor").and_then(serde_json::Value::as_str),
                    Some(claimed.as_str()),
                    "a request-body name became the audit actor: {e}"
                );
            }
        }
    }
}

#[then(regex = r"^the audit log records node-(\d+)'s refused drain \(I-N6\)$")]
async fn then_refusal_audited(w: &mut KisekiWorld, node_id: u64) {
    assert_lifecycle_audited(w, &[format!("node {node_id}: DrainRefused")]).await;
}

#[then(regex = r"^the audit log records node-(\d+) going Active to Draining to Evicted \(I-N6\)$")]
async fn then_eviction_audited(w: &mut KisekiWorld, node_id: u64) {
    assert_lifecycle_audited(
        w,
        &[
            format!("node {node_id}: Active -> Draining"),
            format!("node {node_id}: Draining -> Evicted"),
        ],
    )
    .await;
}

#[then(regex = r"^the audit log records node-(\d+)'s drain as aborted \(I-N6\)$")]
async fn then_abort_audited(w: &mut KisekiWorld, node_id: u64) {
    assert_lifecycle_audited(
        w,
        &[
            format!("node {node_id}: Active -> Draining"),
            format!("node {node_id}: Draining -> Active (drain aborted"),
        ],
    )
    .await;
}

/// #342: drain `node_id` through whichever node leads the control plane
/// (the submit is leader-only, as namespace-create is).
#[when(regex = r"^the operator drains node-(\d+)$")]
async fn when_operator_drains(w: &mut KisekiWorld, node_id: u64) {
    let ports: Vec<(u64, u16)> = {
        let g = cluster(w);
        g.nodes().map(|n| (n.node_id, n.ports.metrics)).collect()
    };
    let http = reqwest::Client::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut last = String::new();
    loop {
        for (nid, port) in &ports {
            let url = format!("http://127.0.0.1:{port}/admin/drains");
            match http
                .post(&url)
                .json(&serde_json::json!({"node_id": node_id, "admin": "ops"}))
                .send()
                .await
            {
                Ok(r) if r.status().as_u16() == 202 => return,
                Ok(r) => {
                    last = format!(
                        "node-{nid} HTTP {} {}",
                        r.status(),
                        r.text().await.unwrap_or_default()
                    )
                }
                Err(e) => last = format!("node-{nid} {e}"),
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "drain of node-{node_id} not accepted within 30s (last: {last})"
        );
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

/// I-N3: every shard of the namespace ends with 3 voters, none of them the
/// drained node, which holds no slot at all. Read from node `from`.
#[then(
    regex = r"^node-(\d+) holds no slot in any shard of the namespace, which keep (\d+) voters each, seen from node-(\d+)$"
)]
async fn then_drained_node_holds_no_slot(
    w: &mut KisekiWorld,
    drained: u64,
    want: usize,
    from: u64,
) {
    let ids: Vec<String> = w
        .cluster
        .name_index_state
        .get("fwd_shard_ids")
        .expect("the namespace step must run first")
        .split(',')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    let port = {
        let g = cluster(w);
        g.node(from).ports.metrics
    };
    let http = reqwest::Client::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let mut last = String::new();
        let mut ok = true;
        for sid in &ids {
            let url = format!("http://127.0.0.1:{port}/cluster/shards/{sid}/leader");
            let json: serde_json::Value = match http.get(&url).send().await {
                Ok(r) => r.json().await.unwrap_or_default(),
                Err(e) => serde_json::json!({ "error": e.to_string() }),
            };
            let ids_of = |k: &str| -> Vec<u64> {
                json.get(k)
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(serde_json::Value::as_u64).collect())
                    .unwrap_or_default()
            };
            let voters = ids_of("voters");
            let members = ids_of("raft_members");
            if voters.len() != want || members.contains(&drained) || members.is_empty() {
                last = format!("shard {sid}: {json}");
                ok = false;
                break;
            }
        }
        if ok {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "drain of node-{drained} did not converge (I-N3): {last}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// ADR-035 phase 3: once no shard holds the drained node, the control
/// plane marks it Evicted.
#[then(regex = r"^node-1's admin HTTP API reports node-(\d+) Evicted$")]
async fn then_node_evicted(w: &mut KisekiWorld, node_id: u64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let listed = {
            let guard = cluster(w);
            get_json(guard.node(1), "admin/drains").await
        };
        let evicted = listed
            .get("drains")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .any(|d| {
                d.get("node_id").and_then(serde_json::Value::as_u64) == Some(node_id)
                    && d.get("state").and_then(serde_json::Value::as_str) == Some("Evicted")
            });
        if evicted {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "node-{node_id} not Evicted within 30s: {listed}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

#[then("node-1's admin HTTP API lists no drain in progress")]
async fn then_no_drain_listed(w: &mut KisekiWorld) {
    let guard = cluster(w);
    let listed = get_json(guard.node(1), "admin/drains").await;
    let draining: Vec<_> = listed
        .get("drains")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter(|d| d.get("state").and_then(serde_json::Value::as_str) == Some("Draining"))
        .collect();
    assert!(
        draining.is_empty(),
        "a refused drain must record nothing: {listed}"
    );
}

// ---------------------------------------------------------------------------
// P3a DeltaLogPruned refusal contract (error-taxonomy 41b23b5, GH #223).
//
// The cluster harness pins KISEKI_WATERMARK_ADVANCE_INTERVAL_MS high,
// so the supervisor's own watermark round never advances a harnessed
// shard's GC boundary — these steps advance it explicitly through the
// `/admin/test/shard/{id}/advance-watermark/{pos}` knob (real Raft
// AdvanceWatermark consensus + state-machine prune, not a mock) on a
// scenario-private 1-shard namespace, then assert SplitShard refuses
// with the typed FAILED_PRECONDITION refusal.
// ---------------------------------------------------------------------------

#[given("a fresh single-shard lifecycle namespace created via admin HTTP")]
async fn given_fresh_lifecycle_namespace(w: &mut KisekiWorld) {
    // Snapshot (node_id, metrics_port) without holding the borrow
    // across awaits. namespace-create is leader-only and the HTTP
    // handler does not forward — hit every node until the
    // control-plane leader accepts (same shape as
    // `when_admin_create_sharded_ns`).
    let ports: Vec<(u64, u16)> = {
        let g = cluster(w);
        g.nodes().map(|n| (n.node_id, n.ports.metrics)).collect()
    };
    let body = serde_json::json!({
        "namespace_id": uuid::Uuid::new_v4().to_string(),
        "tenant_id": uuid::Uuid::new_v4().to_string(),
        "shards": 1,
    });
    let http = reqwest::Client::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut shard_id: Option<String> = None;
    let mut last_err = String::new();
    'outer: loop {
        for (node_id, port) in &ports {
            let url = format!("http://127.0.0.1:{port}/admin/topology/namespaces");
            match http.post(&url).json(&body).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let json: serde_json::Value = resp.json().await.unwrap_or_default();
                    if status.is_success() {
                        shard_id = json
                            .get("shards")
                            .and_then(|s| s.as_array())
                            .and_then(|arr| arr.first())
                            .and_then(|s| s.get("shard_id"))
                            .and_then(|v| v.as_str())
                            .map(String::from);
                        break 'outer;
                    }
                    last_err = format!("node-{node_id} HTTP {status}: {json}");
                }
                Err(e) => last_err = format!("node-{node_id} POST failed: {e}"),
            }
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    let shard_id = shard_id.unwrap_or_else(|| {
        panic!("lifecycle namespace-create not accepted within 30s (last: {last_err})")
    });

    // Wait for the fresh shard to elect a raft leader — the
    // advance-watermark knob below is a leader-only `client_write`,
    // so without a leader every node would 409 forever.
    let probe_port = ports[0].1;
    let leader_deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let url = format!("http://127.0.0.1:{probe_port}/cluster/shards/{shard_id}/leader");
        let leader: Option<u64> = match http.get(&url).send().await {
            Ok(resp) => resp
                .json::<serde_json::Value>()
                .await
                .ok()
                .and_then(|j| j.get("leader_id").and_then(serde_json::Value::as_u64)),
            Err(_) => None,
        };
        if leader.is_some() {
            break;
        }
        assert!(
            std::time::Instant::now() < leader_deadline,
            "lifecycle shard {shard_id} never elected a raft leader within 20s",
        );
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }

    w.cluster
        .name_index_state
        .insert("lifecycle_shard_id".into(), shard_id);
}

#[when("the test knob advances the lifecycle shard's hydrator watermark past the replay floor")]
async fn when_advance_lifecycle_watermark(w: &mut KisekiWorld) {
    let shard_id = w
        .cluster
        .name_index_state
        .get("lifecycle_shard_id")
        .cloned()
        .expect("lifecycle namespace step must run first");
    let ports: Vec<(u64, u16)> = {
        let g = cluster(w);
        g.nodes().map(|n| (n.node_id, n.ports.metrics)).collect()
    };
    // Position 8 — any value > 1 trips the DeltaLogPruned gate
    // (echoes the boundary=8 the 2026-06-10 Tier-2 run observed on
    // the bootstrap shard). The knob is leader-only; try every node.
    let http = reqwest::Client::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut accepted = false;
    let mut last_err = String::new();
    'outer: loop {
        for (node_id, port) in &ports {
            let url =
                format!("http://127.0.0.1:{port}/admin/test/shard/{shard_id}/advance-watermark/8");
            match http.post(&url).send().await {
                Ok(resp) if resp.status().is_success() => {
                    accepted = true;
                    break 'outer;
                }
                Ok(resp) => last_err = format!("node-{node_id} HTTP {}", resp.status()),
                Err(e) => last_err = format!("node-{node_id} POST failed: {e}"),
            }
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    assert!(
        accepted,
        "advance-watermark knob not accepted by any node within 20s \
         (last: {last_err}) — is KISEKI_ENABLE_TEST_KNOBS=1 set on the harness?",
    );
    // The knob acks after the shard LEADER applied the replicated
    // AdvanceWatermark; the SplitShard below may be served by a
    // different node (control-plane forwarding) whose replica applies
    // one heartbeat later (~ms). 1 s is 10-100× margin — and the deep
    // gate inside `redistribute_upper_half` keeps the refusal correct
    // even if the handler's fail-fast read were to lag.
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
}

#[then(
    "SplitShard for the lifecycle shard via node-1 admin gRPC is refused as FAILED_PRECONDITION citing a pruned delta log"
)]
async fn then_split_lifecycle_refused(w: &mut KisekiWorld) {
    let shard_id = w
        .cluster
        .name_index_state
        .get("lifecycle_shard_id")
        .cloned()
        .expect("lifecycle namespace step must run first");
    let port = node1_admin_port(w);
    let mut client = admin_client_for_port(port).await;
    let resp = client
        .split_shard(pb::SplitShardRequest {
            shard_id: shard_id.clone(),
            pivot_key: String::new(),
        })
        .await;
    match resp {
        Ok(r) => panic!(
            "GH #223: SplitShard on the pruned lifecycle shard {shard_id} must \
             refuse, but it SUCCEEDED (right_shard_id={}) — the DeltaLogPruned \
             gate silently lost the pruned history",
            r.into_inner().right_shard_id,
        ),
        Err(s) => {
            // Assert the error CLASS (typed refusal → gRPC
            // FAILED_PRECONDITION, matching kiseki_log::grpc::
            // to_status) plus the minimal pruned-delta-log marker
            // that distinguishes it from MaintenanceMode (which
            // shares the class) — NOT the full message string.
            assert_eq!(
                s.code(),
                tonic::Code::FailedPrecondition,
                "GH #223: expected FAILED_PRECONDITION refusal, got {:?}: {}",
                s.code(),
                s.message(),
            );
            assert!(
                s.message().contains("pruned"),
                "GH #223: refusal must cite the pruned delta log \
                 (DeltaLogPruned), got: {}",
                s.message(),
            );
        }
    }
}

#[then("every node logged the apply hook registering the new shard locally")]
async fn then_apply_hook_fired_on_every_node(w: &mut KisekiWorld) {
    // The post-#4 control-plane apply hook hits a metric we already
    // export: each node's `kiseki_raft_transport_registry_size` jumps
    // by +1 when its multiplexed listener gets a new shard
    // registration. Bootstrap baseline is 2 (the per-node bootstrap
    // shard's group + the control-plane group); after a split the
    // gauge should read 3 on every node.
    //
    // The cluster harness is a process-level singleton reused across
    // every `@multi-node` scenario, so a node may have been killed +
    // restarted by an earlier `@leader-change` scenario. Restarted
    // nodes momentarily reset their multiplexed listener registry
    // until the per-shard groups re-register via control-plane
    // hydration. Poll the gauge with a 10 s deadline so we tolerate
    // that catch-up window — the BDD harness covers the existence-of-
    // metric path; the absolute count is timing-sensitive.
    let right = w
        .cluster
        .name_index_state
        .get("split_right_shard_id")
        .cloned()
        .expect("SplitShard step must run first");
    // Sanity — make sure we actually got a new shard id back from
    // the admin RPC (not, say, an empty string).
    assert!(!right.is_empty(), "split must produce a new shard id");

    let ports: Vec<(u64, u16)> = {
        let g = cluster(w);
        g.nodes().map(|n| (n.node_id, n.ports.metrics)).collect()
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut missing: Vec<u64> = Vec::new();
    loop {
        missing.clear();
        for (node_id, metrics_port) in &ports {
            let url = format!("http://127.0.0.1:{metrics_port}/metrics");
            let value = match reqwest::get(&url).await {
                Ok(r) => r
                    .text()
                    .await
                    .map(|body| parse_registry_size(&body))
                    .unwrap_or(0.0),
                Err(_) => 0.0,
            };
            if value < 3.0 {
                missing.push(*node_id);
            }
        }
        if missing.is_empty() {
            return;
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    panic!(
        "ADR-033 §4 cluster-wide split: nodes {missing:?} did not register the \
         new shard's Raft group locally within 10 s — apply hook either did \
         not fire or RaftShardStore::create_shard returned without \
         registration. Expected `kiseki_raft_transport_registry_size >= 3` on \
         every node, got <3 on {missing:?}. (Note: the cluster harness is a \
         process-level singleton; if a prior `@leader-change` scenario killed \
         a node, the restarted node's listener registry takes a few seconds \
         to re-populate via control-plane hydration — the 10 s deadline \
         accommodates that. A persistent failure means the apply hook is \
         genuinely not firing.)",
    );
}

/// I-L15: a topology change reaches every replica through the
/// control-plane log. `GET /cluster/shards/{id}/leader` answers 404 on a
/// node that does not know the shard, so each node must stop answering
/// 404 for the split's new shard. Unlike the registry-size gauge above,
/// this names the new shard, so an earlier split in the same suite run
/// cannot satisfy it.
#[then("every node knows the split's new shard locally")]
async fn then_every_node_knows_new_shard(w: &mut KisekiWorld) {
    let right = w
        .cluster
        .name_index_state
        .get("split_right_shard_id")
        .cloned()
        .expect("SplitShard step must run first");
    let guard = cluster(w);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    for n in guard.nodes() {
        let url = n.admin_url(&format!("cluster/shards/{right}/leader"));
        loop {
            let status = n.http.get(&url).send().await.map(|r| r.status());
            if matches!(status, Ok(s) if s != reqwest::StatusCode::NOT_FOUND) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "node-{} does not know the split's new shard {right} within 10s \
                 (last: {status:?}) — the topology change did not reach it (I-L15)",
                n.node_id,
            );
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
}

/// Parse `kiseki_raft_transport_registry_size` from a Prometheus
/// text-format scrape. Returns `0.0` when the metric is missing —
/// the scenario assertion treats that as a failure too.
fn parse_registry_size(body: &str) -> f64 {
    for line in body.lines() {
        if line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("kiseki_raft_transport_registry_size") {
            // The gauge has no labels; everything after the metric
            // name is `<whitespace><value>`.
            return rest.trim().parse::<f64>().unwrap_or(0.0);
        }
    }
    0.0
}

/// GH #99: drive the multi-shard `topology namespace-create` HTTP
/// admin endpoint against the real spawned cluster, then assert every
/// fresh shard elects a real raft leader. Pre-fix the namespace-create
/// handler submits the `CreateNamespace` control command (apply hook
/// registers each shard's group on every node) but never initializes
/// per-shard membership, so the shards sit at `leader_id=null` forever
/// and the `then` step times out.
#[when(regex = r"^the admin creates a (\d+)-shard namespace via admin HTTP$")]
async fn when_admin_create_sharded_ns(w: &mut KisekiWorld, shards: u32) {
    // Snapshot (node_id, metrics_port) without holding the borrow
    // across awaits. `submit` is leader-only (openraft `client_write`
    // errors on followers → HTTP 421), so try every node until one
    // accepts the create — robust against leadership having rotated in
    // an earlier @leader-change scenario on this singleton cluster.
    let ports: Vec<(u64, u16)> = {
        let g = cluster(w);
        g.nodes().map(|n| (n.node_id, n.ports.metrics)).collect()
    };
    let namespace_id = uuid::Uuid::new_v4().to_string();
    let tenant_id = uuid::Uuid::new_v4().to_string();
    let body = serde_json::json!({
        "namespace_id": namespace_id,
        "tenant_id": tenant_id,
        "shards": shards,
    });
    let http = reqwest::Client::new();

    // `submit` is leader-only and the HTTP handler does NOT forward to
    // the leader (unlike the gRPC SplitShard path), so we hit every
    // node until the control-plane leader accepts. Retry on a deadline
    // because the control-plane group's own election can still be in
    // flight right after `Given a 3-node kiseki cluster` (that step
    // only waits on the bootstrap *shard* leader).
    let mut created: Option<(u16, Vec<String>)> = None;
    let mut last_err = String::new();
    let create_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    'outer: loop {
        for (node_id, port) in &ports {
            let url = format!("http://127.0.0.1:{port}/admin/topology/namespaces");
            match http.post(&url).json(&body).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let json: serde_json::Value = resp.json().await.unwrap_or_default();
                    if status.is_success() {
                        let shard_ids: Vec<String> = json
                            .get("shards")
                            .and_then(|s| s.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|s| {
                                        s.get("shard_id").and_then(|v| v.as_str()).map(String::from)
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        assert_eq!(
                            shard_ids.len(),
                            shards as usize,
                            "namespace-create returned {} shard ids, expected {shards}",
                            shard_ids.len(),
                        );
                        created = Some((*port, shard_ids));
                        break 'outer;
                    }
                    last_err = format!("node-{node_id} HTTP {status}: {json}");
                }
                Err(e) => last_err = format!("node-{node_id} POST failed: {e}"),
            }
        }
        if std::time::Instant::now() >= create_deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }

    let (leader_port, shard_ids) = created.unwrap_or_else(|| {
        panic!("namespace-create was not accepted by any node within 30s (last: {last_err})")
    });

    w.cluster
        .name_index_state
        .insert("ns99_leader_port".into(), leader_port.to_string());
    w.cluster
        .name_index_state
        .insert("ns99_shard_ids".into(), shard_ids.join(","));
    w.cluster
        .name_index_state
        .insert("ns99_namespace_id".into(), namespace_id);
    w.cluster
        .name_index_state
        .insert("ns99_tenant_id".into(), tenant_id);
    w.last_error = None;
}

/// I-A7: S3 `CreateBucket` of a fresh bucket, which provisions its
/// namespace through the gateway's first touch. Sent to a control-plane
/// follower, which records it and forwards the command to the leader. Before
/// 2026-12-23 a follower made a local namespace instead, with no record.
#[when("a client creates a new S3 bucket on a control-plane follower")]
async fn when_create_new_bucket_on_follower(w: &mut KisekiWorld) {
    let bucket = format!("ia7-{}", uuid::Uuid::new_v4().simple());
    let (base, http) = {
        let g = cluster(w);
        let leader = control_leader(g).await;
        let n = g
            .running_nodes()
            .find(|n| n.node_id != leader)
            .expect("a node other than the control-plane leader");
        (n.s3_base.clone(), n.http.clone())
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let last = match http.put(format!("{base}/{bucket}")).send().await {
            Ok(r) if r.status().is_success() => break,
            Ok(r) => format!("HTTP {}", r.status()),
            Err(e) => e.to_string(),
        };
        assert!(
            std::time::Instant::now() < deadline,
            "CreateBucket {bucket} not accepted within 60s (last: {last})"
        );
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    w.cluster
        .name_index_state
        .insert("ia7_bucket".into(), bucket);
}

/// I-A7: each namespace's `CreateNamespace` has a `requested` and an
/// `applied` record in its owner's trail on every node's replica of the
/// audit log.
#[then(
    "every node's audit log records both namespace creations, requested and applied, in each owner's trail"
)]
async fn then_namespace_creations_audited(w: &mut KisekiWorld) {
    let get = |k: &str| {
        w.cluster
            .name_index_state
            .get(k)
            .cloned()
            .unwrap_or_else(|| panic!("{k} was not recorded by an earlier step"))
    };
    let bucket = get("ia7_bucket");
    // The gateway's bucket-to-namespace map (`s3_server::namespace_from_bucket`),
    // and the S3 fallback tenant, the bootstrap org (`runtime.rs` `bootstrap_tenant`).
    let bucket_ns = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, bucket.as_bytes()).to_string();
    let owners = [
        (get("ns99_namespace_id"), get("ns99_tenant_id")),
        (bucket_ns, uuid::Uuid::from_u128(1).to_string()),
    ];
    let has = |events: &[serde_json::Value], ns: &str, phase: &str| {
        events.iter().any(|e| {
            e.get("description")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|d| {
                    d.starts_with(&format!("CreateNamespace {ns} "))
                        && d.ends_with(&format!(": {phase}"))
                })
        })
    };
    let g = cluster(w);
    for node in g.nodes() {
        for (ns, tenant) in &owners {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let events = loop {
                let events = tenant_audit_events_on_node(node, tenant).await;
                let done = has(&events, ns, "requested") && has(&events, ns, "applied");
                if done || std::time::Instant::now() >= deadline {
                    break events;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            };
            for phase in ["requested", "applied"] {
                assert!(
                    has(&events, ns, phase),
                    "node-{}'s trail for tenant {tenant} lacks CreateNamespace {ns} {phase} (I-A7); \
                     CreateNamespace records: {:?}",
                    node.node_id,
                    events
                        .iter()
                        .filter_map(|e| e.get("description").and_then(serde_json::Value::as_str))
                        .filter(|d| d.starts_with("CreateNamespace"))
                        .collect::<Vec<_>>()
                );
            }
        }
    }
}

/// One node's own replica of `tenant`'s audit trail (no fan-out).
pub(crate) async fn tenant_audit_events_on_node(
    node: &crate::steps::cluster_harness::NodeHandle,
    tenant: &str,
) -> Vec<serde_json::Value> {
    let url = node.admin_url(&format!(
        "admin/audit/query?tenant={tenant}&local_only=true&limit=500"
    ));
    let resp = node
        .http
        .get(&url)
        .send()
        .await
        .unwrap_or_else(|e| panic!("GET {url}: {e}"));
    let status = resp.status();
    let json: serde_json::Value = resp
        .json()
        .await
        .unwrap_or_else(|e| panic!("tenant audit query ({status}) was not JSON: {e}"));
    assert!(status.is_success(), "GET {url}: {status} {json}");
    json.get("events")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default()
}

#[then(
    regex = r"^every shard of that namespace elects a raft leader distributed across the cluster within (\d+)s$"
)]
async fn then_every_shard_has_leader(w: &mut KisekiWorld, secs: u64) {
    let port: u16 = w
        .cluster
        .name_index_state
        .get("ns99_leader_port")
        .and_then(|s| s.parse().ok())
        .expect("namespace-create step must run first");
    let shard_ids: Vec<String> = w
        .cluster
        .name_index_state
        .get("ns99_shard_ids")
        .map(|s| s.split(',').map(String::from).collect())
        .expect("namespace-create step must run first");

    let http = reqwest::Client::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    let mut without_leader: Vec<String> = Vec::new();
    // shard_id -> elected leader node id (GH #101 distribution check).
    let mut leaders: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    loop {
        without_leader.clear();
        leaders.clear();
        for shard_id in &shard_ids {
            let url = format!("http://127.0.0.1:{port}/cluster/shards/{shard_id}/leader");
            let leader: Option<u64> = match http.get(&url).send().await {
                Ok(resp) => resp
                    .json::<serde_json::Value>()
                    .await
                    .ok()
                    .and_then(|j| j.get("leader_id").and_then(serde_json::Value::as_u64)),
                Err(_) => None,
            };
            match leader {
                Some(id) => {
                    leaders.insert(shard_id.clone(), id);
                }
                None => without_leader.push(shard_id.clone()),
            }
        }
        if without_leader.is_empty() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            panic!(
                "GH #99: {} of {} shards never elected a raft leader within {secs}s \
                 (leader_id stayed null): {without_leader:?}. The control-plane apply \
                 hook registered each shard's per-shard Raft group on every node, but \
                 the assigned leader never called initialize_membership — so the groups \
                 sit as empty-membership learners that can never elect a leader or \
                 accept a write.",
                without_leader.len(),
                shard_ids.len(),
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    // GH #101: leadership must distribute across the cluster, not pile
    // onto the control-plane leader. `compute_shard_ranges` assigns
    // leader_node round-robin, and each assigned leader initializes its
    // own shards, so a 6-shard namespace on a 3-node cluster should land
    // leaders on more than one node.
    let distinct: std::collections::HashSet<u64> = leaders.values().copied().collect();
    assert!(
        distinct.len() > 1,
        "GH #101: all {} shard leaders landed on a single node {distinct:?} — per-shard \
         leadership did not distribute across the cluster (expected the assigned \
         leader_node round-robin to spread leaders over multiple nodes). leaders={leaders:?}",
        shard_ids.len(),
    );
}

/// Deterministic bench tenant/namespace UUIDs — must match
/// `kiseki-client::bench::bench_default_ids` so a no-flag `kiseki-client
/// bench` writes to the namespace this step creates.
const BENCH_TENANT_UUID: &str = "179e565c-d506-5c59-8f82-7ae6e13f0aff";
const BENCH_NAMESPACE_UUID: &str = "6658810a-1c4d-564c-a888-7564b5e9e576";

/// GH #102: create the *bench* namespace (the deterministic UUIDs the
/// bench client defaults to) with an explicit shard count, so a
/// subsequent `kiseki-client bench` exercises the multi-shard
/// native-proxied write/read path that failed 100% on reads in the
/// 2026-05-27 GCP run.
#[when(regex = r"^the admin creates the bench namespace with (\d+) shards via admin HTTP$")]
async fn when_create_bench_namespace(w: &mut KisekiWorld, shards: u32) {
    let ports: Vec<(u64, u16)> = {
        let g = cluster(w);
        g.nodes().map(|n| (n.node_id, n.ports.metrics)).collect()
    };
    let body = serde_json::json!({
        "namespace_id": BENCH_NAMESPACE_UUID,
        "tenant_id": BENCH_TENANT_UUID,
        "shards": shards,
    });
    let http = reqwest::Client::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut last = String::new();
    loop {
        for (node_id, port) in &ports {
            let url = format!("http://127.0.0.1:{port}/admin/topology/namespaces");
            if let Ok(resp) = http.post(&url).json(&body).send().await {
                let status = resp.status();
                if status.is_success() {
                    return;
                }
                last = format!("node-{node_id} HTTP {status}");
            }
        }
        if std::time::Instant::now() >= deadline {
            panic!("bench namespace-create not accepted within 30s (last: {last})");
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

/// Locate the host-built `kiseki-client` binary (native feature) the
/// bench runs from. Mirrors `find_server_binary` in the harness.
fn find_kiseki_client() -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("KISEKI_CLIENT_BIN") {
        let path = std::path::PathBuf::from(p);
        if path.exists() {
            return Some(path);
        }
    }
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace = manifest
        .ancestors()
        .find(|p| p.join("Cargo.lock").exists())?;
    // Prefer `debug` — the harness spawns `target/debug/kiseki-server`,
    // so the debug client matches the server's build epoch. A stale
    // `target/release/kiseki-client` (e.g. days old) speaking an older
    // native-TCP framing against today's server hangs the bench rather
    // than failing — checking debug first avoids that trap.
    for profile in ["debug", "release"] {
        let cand = workspace.join("target").join(profile).join("kiseki-client");
        if cand.exists() {
            return Some(cand);
        }
    }
    None
}

/// GH #102: drive the exact GCP tool — `kiseki-client bench` over the
/// TCP-framed native port (`ds_tcp`, ADR-042 §2.2) — against node-1, on
/// the multi-shard bench namespace. `get-heavy` self-warms (writes
/// objects, then reads them); on the 2026-05-27 GCP run that returned
/// 0 ops / all errors ("AEAD authentication failed" after EC decode).
/// Asserts the shape lands ops with no errors.
#[then(regex = r"^kiseki-client (put-heavy|get-heavy|mixed) via node-1 lands ops over native TCP$")]
async fn then_bench_lands_ops(w: &mut KisekiWorld, shape: String) {
    let port = cluster(w).node(1).ports.ds_tcp;
    let Some(client) = find_kiseki_client() else {
        panic!(
            "kiseki-client binary not found — build with \
             `cargo build -p kiseki-client --features native --bin kiseki-client` \
             or set KISEKI_CLIENT_BIN",
        );
    };
    let endpoint = format!("kiseki://127.0.0.1:{port}");
    let shape_arg = shape.clone();
    // `std::process` (tokio's `process` feature isn't enabled in this
    // crate) on a blocking pool so the bench's ~12 s run doesn't stall
    // the async worker.
    let client_str = client.to_string_lossy().into_owned();
    let out = tokio::task::spawn_blocking(move || {
        // Hard wall-clock cap via coreutils `timeout` — a 5 s bench
        // that runs longer is wedged (e.g. a binary/protocol mismatch
        // or a real write/read hang); `timeout` SIGKILLs it at 60 s
        // (exit 124) so the step fails fast instead of blocking the
        // whole test run for tens of minutes.
        std::process::Command::new("timeout")
            .args([
                "60",
                &client_str,
                "bench",
                "--endpoint",
                &endpoint,
                "--shape",
                &shape_arg,
                "--concurrency",
                "8",
                "--object-size",
                "4096",
                "--duration-secs",
                "5",
                "--warmup-objects",
                "16",
                "--json",
            ])
            .output()
    })
    .await
    .expect("join bench task")
    .unwrap_or_else(|e| panic!("spawn kiseki-client bench: {e}"));
    if out.status.code() == Some(124) {
        panic!(
            "kiseki-client {shape} bench did NOT finish within 60s (5s bench) — wedged. \
             stderr={}",
            String::from_utf8_lossy(&out.stderr),
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .unwrap_or_else(|| {
            panic!(
                "bench produced no JSON result. status={:?} stderr={}",
                out.status,
                String::from_utf8_lossy(&out.stderr),
            )
        });
    let result: serde_json::Value = serde_json::from_str(line).expect("parse bench JSON result");
    let ops = result
        .get("ops")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let errors = result
        .get("errors")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(u64::MAX);
    assert!(
        ops > 0 && errors == 0,
        "GH #102: `{shape}` on the multi-shard bench namespace must land ops with no errors, \
         got ops={ops} errors={errors}. Full: {result}",
    );
}

/// GH #102 end-to-end guard (adversary Finding 3, ADR-044). N clients
/// **concurrently** PUT IDENTICAL content (the bench's `0xa5` payload —
/// the literal #102 trigger) to distinct S3 keys on the 6-node EC-4+2
/// cluster. Identical content ⇒ one content-addressed `chunk_id`, and
/// the concurrency races past the dedup-skip so multiple seals hit the
/// EC fan-out at once. Pre-fix (random nonce) the per-node fragments +
/// crypto registry tore → AEAD fail on read; convergent encryption
/// (deterministic nonce) makes every seal byte-identical, so the reads
/// stay consistent. S3-only — does not need the native proxy (#103).
#[when(regex = r"^(\d+) clients concurrently PUT identical 1MB content to distinct keys$")]
async fn when_concurrent_identical_puts(w: &mut KisekiWorld, n: usize) {
    // Stage 1: discover the leader without holding the cluster borrow
    // across an await (S3 PUT to a follower 307s; the "default" bucket
    // is single-shard, led by the bootstrap/control-plane leader).
    let (n1_info_url, n1_http) = {
        let n1 = cluster(w).node(1);
        (n1.admin_url("cluster/info"), n1.http.clone())
    };
    let leader_id = match n1_http.get(&n1_info_url).send().await {
        Ok(r) if r.status().is_success() => r
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|j| j.get("leader_id").and_then(serde_json::Value::as_u64))
            .unwrap_or(1),
        _ => 1,
    };
    let (s3_base, http) = {
        let leader = cluster(w).node(leader_id);
        (leader.s3_base.clone(), leader.http.clone())
    };

    let payload = vec![0xa5u8; 1024 * 1024];
    let keys: Vec<String> = (0..n)
        .map(|i| format!("dedup-{}-{i}", uuid::Uuid::new_v4().simple()))
        .collect();

    // Fire all PUTs concurrently.
    let puts = keys.iter().map(|key| {
        let url = format!("{s3_base}/default/{key}");
        let http = http.clone();
        let body = payload.clone();
        async move { (url.clone(), http.put(&url).body(body).send().await) }
    });
    let results = futures::future::join_all(puts).await;
    for (url, res) in &results {
        match res {
            Ok(resp) => assert!(
                resp.status().is_success(),
                "concurrent PUT {url} returned {}",
                resp.status(),
            ),
            Err(e) => panic!("concurrent PUT {url} failed: {e}"),
        }
    }
    w.cluster
        .name_index_state
        .insert("dedup_keys".into(), keys.join(","));
}

#[then(regex = r"^S3 GET of each key from node-(\d+) returns the identical 1MB$")]
async fn then_get_each_dedup_key(w: &mut KisekiWorld, node_id: u64) {
    let keys: Vec<String> = w
        .cluster
        .name_index_state
        .get("dedup_keys")
        .map(|s| s.split(',').map(String::from).collect())
        .expect("the concurrent-PUT step must run first");
    let (s3_base, http) = {
        let node = cluster(w).node(node_id);
        (node.s3_base.clone(), node.http.clone())
    };
    let expected = vec![0xa5u8; 1024 * 1024];
    for key in &keys {
        let url = format!("{s3_base}/default/{key}");
        // Followers hydrate the composition via Raft; poll up to 30s.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let body = loop {
            if let Ok(resp) = http.get(&url).send().await {
                if resp.status().is_success() {
                    break resp.bytes().await.expect("read body").to_vec();
                }
            }
            if std::time::Instant::now() >= deadline {
                panic!("S3 GET {url} from node-{node_id} never succeeded within 30s");
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        };
        assert_eq!(
            body.len(),
            expected.len(),
            "node-{node_id} {key}: length mismatch"
        );
        assert_eq!(
            body, expected,
            "GH #102: node-{node_id} {key}: dedup'd EC chunk decrypted to wrong bytes \
             (convergent encryption torn?)",
        );
    }
}

// ---------------------------------------------------------------------
// GH #111: distributed multi-shard write forwarding (S3 ingress).
// ---------------------------------------------------------------------

/// Bootstrap tenant (`OrgId(Uuid::from_u128(1))`) — the single tenant
/// the harness's plaintext data plane writes under.
const FWD_BOOTSTRAP_TENANT: &str = "00000000-0000-0000-0000-000000000001";

/// Deterministic, distinct, high-entropy payload per object index, so a
/// read-back can recompute the expected bytes without storing them.
fn ms_payload(index: usize, kb: usize) -> Vec<u8> {
    let mut data = vec![0u8; kb * 1024];
    let mut x = (index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    for chunk in data.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let b = x.to_le_bytes();
        for (j, bb) in chunk.iter_mut().enumerate() {
            *bb = b[j];
        }
    }
    data
}

#[given(
    regex = r#"^a (\d+)-shard namespace "([^"]+)" with leaders distributed across the cluster$"#
)]
async fn given_sharded_ns_for_s3(w: &mut KisekiWorld, shards: u32, bucket: String) {
    // namespace_id MUST be UUIDv5(NAMESPACE_DNS, bucket) so the S3
    // gateway routes `PUT /<bucket>/...` to this namespace.
    let nsid = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, bucket.as_bytes()).to_string();
    let ports: Vec<(u64, u16)> = {
        let g = cluster(w);
        g.nodes().map(|n| (n.node_id, n.ports.metrics)).collect()
    };
    let body = serde_json::json!({
        "namespace_id": nsid,
        "tenant_id": FWD_BOOTSTRAP_TENANT,
        "shards": shards,
    });
    let http = reqwest::Client::new();
    // namespace-create is leader-only (the HTTP handler does not forward);
    // hit every node until the control-plane leader accepts.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut accepted = false;
    let mut last = String::new();
    let mut shard_ids: Vec<String> = Vec::new();
    'outer: loop {
        for (nid, port) in &ports {
            let url = format!("http://127.0.0.1:{port}/admin/topology/namespaces");
            match http.post(&url).json(&body).send().await {
                Ok(r) if r.status().is_success() => {
                    // GH #255: keep the created shard ids so volume /
                    // catch-up scenarios can assert per-shard
                    // convergence via /cluster/shards/{id}/leader.
                    let json: serde_json::Value = r.json().await.unwrap_or_default();
                    shard_ids = json
                        .get("shards")
                        .and_then(|s| s.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|s| {
                                    s.get("shard_id").and_then(|v| v.as_str()).map(String::from)
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    accepted = true;
                    break 'outer;
                }
                Ok(r) => last = format!("node-{nid} HTTP {}", r.status()),
                Err(e) => last = format!("node-{nid} {e}"),
            }
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    assert!(
        accepted,
        "namespace-create for '{bucket}' ({shards} shards) not accepted within 30s (last: {last})"
    );
    // Settle: shard leaders elect + the shard map hydrates on every node.
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    w.cluster
        .name_index_state
        .insert("fwd_bucket".into(), bucket);
    w.cluster
        .name_index_state
        .insert("fwd_shard_ids".into(), shard_ids.join(","));
}

#[when(regex = r"^(\d+) distinct (\d+)KB objects are written via S3 to node-(\d+)$")]
async fn when_distinct_s3_writes_to_node(w: &mut KisekiWorld, n: usize, kb: usize, node_id: u64) {
    let bucket = w
        .cluster
        .name_index_state
        .get("fwd_bucket")
        .expect("the namespace step must run first")
        .clone();
    let (s3_base, http) = {
        let nd = cluster(w).node(node_id);
        (nd.s3_base.clone(), nd.http.clone())
    };
    let mut fail = 0usize;
    let mut etags = Vec::with_capacity(n);
    for i in 0..n {
        let url = format!("{s3_base}/{bucket}/o-{i}");
        match http.put(&url).body(ms_payload(i, kb)).send().await {
            Ok(r) if r.status().is_success() => {
                if let Some(e) = r.headers().get("etag").and_then(|v| v.to_str().ok()) {
                    etags.push(e.trim_matches('"').to_owned());
                }
            }
            Ok(r) => {
                fail += 1;
                eprintln!("#111 PUT o-{i} -> {}", r.status());
            }
            Err(e) => {
                fail += 1;
                eprintln!("#111 PUT o-{i} error: {e}");
            }
        }
    }
    w.cluster
        .name_index_state
        .insert("fwd_count".into(), n.to_string());
    w.cluster
        .name_index_state
        .insert("fwd_kb".into(), kb.to_string());
    w.cluster
        .name_index_state
        .insert("fwd_writefail".into(), fail.to_string());
    w.cluster
        .name_index_state
        .insert("fwd_etags".into(), etags.join(","));
}

/// D28k (`I-N5`): after the drain, every fragment of every object's chunks
/// is held by some node other than the drained one. Under EC 4+2 that is
/// all six fragment indices; without evacuation the drained node's index
/// is missing from the rest.
#[then(
    regex = r"^every chunk of the objects has all (\d+) fragments on nodes other than node-(\d+)$"
)]
async fn then_chunks_evacuated(w: &mut KisekiWorld, width: u32, drained: u64) {
    let etags: Vec<String> = w
        .cluster
        .name_index_state
        .get("fwd_etags")
        .expect("write step")
        .split(',')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    assert!(!etags.is_empty(), "the write step recorded no ETags");
    let guard = cluster(w);
    let mut chunks = std::collections::BTreeSet::new();
    for etag in &etags {
        chunks.extend(crate::steps::multi_node::composition_chunks_any_node(guard, etag).await);
    }
    assert!(
        !chunks.is_empty(),
        "no chunks found for {} objects",
        etags.len()
    );
    let mut short = Vec::new();
    for c in &chunks {
        let mut held = std::collections::BTreeSet::new();
        for node in guard.nodes().filter(|n| n.node_id != drained) {
            let v = get_json(node, &format!("admin/test/chunk/{c}")).await;
            // Fragment 0 may be stored as the whole chunk (PutFragment
            // writes index 0 through `write_chunk`), so it is read from
            // `fragment0_bytes`: what `GetFragment(0)` serves. Not
            // `has_chunk_local`, which the EC writer's dataless dedup
            // record also sets.
            if v.get("fragment0_bytes")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0)
                > 0
            {
                held.insert(0);
            }
            for f in v
                .get("fragments_local")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_u64)
            {
                held.insert(f);
            }
        }
        if held.len() < width as usize {
            short.push(format!("{c}: {held:?}"));
        }
    }
    assert!(
        short.is_empty(),
        "{} of {} chunks lack a fragment off node-{drained}: {short:?}",
        short.len(),
        chunks.len()
    );
}

#[then("every S3 write committed with no errors")]
async fn then_fwd_writes_no_errors(w: &mut KisekiWorld) {
    let fail: usize = w
        .cluster
        .name_index_state
        .get("fwd_writefail")
        .and_then(|s| s.parse().ok())
        .unwrap_or(usize::MAX);
    assert_eq!(
        fail, 0,
        "GH #111: distributed multi-shard S3 writes must all commit by forwarding to the \
         shard leader; {fail} failed (pre-fix these 500'd with 'leader unavailable')"
    );
}

#[then(regex = r"^each object reads back identically from node-(\d+)$")]
async fn then_fwd_reads_back(w: &mut KisekiWorld, node_id: u64) {
    let bucket = w
        .cluster
        .name_index_state
        .get("fwd_bucket")
        .expect("namespace step")
        .clone();
    let n: usize = w
        .cluster
        .name_index_state
        .get("fwd_count")
        .and_then(|s| s.parse().ok())
        .expect("write step");
    let kb: usize = w
        .cluster
        .name_index_state
        .get("fwd_kb")
        .and_then(|s| s.parse().ok())
        .expect("write step");
    // Settle for the committed appends to replicate to the read node.
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    let (s3_base, http) = {
        let nd = cluster(w).node(node_id);
        (nd.s3_base.clone(), nd.http.clone())
    };
    let mut gf = 0usize;
    let mut mm = 0usize;
    for i in 0..n {
        let url = format!("{s3_base}/{bucket}/o-{i}");
        match http.get(&url).send().await {
            Ok(r) if r.status().is_success() => {
                let got = r.bytes().await.expect("body");
                if got[..] != ms_payload(i, kb)[..] {
                    mm += 1;
                    eprintln!("#111 GET o-{i} from node-{node_id}: byte mismatch");
                }
            }
            Ok(r) => {
                gf += 1;
                eprintln!("#111 GET o-{i} from node-{node_id} -> {}", r.status());
            }
            Err(e) => {
                gf += 1;
                eprintln!("#111 GET o-{i} error: {e}");
            }
        }
    }
    assert_eq!(
        (gf, mm),
        (0, 0),
        "GH #111: every object must read back identically from node-{node_id} \
         (get-failures={gf}, mismatches={mm})"
    );
}

// ---------------------------------------------------------------------------
// GH #115 — capacity-management @integration steps
// ---------------------------------------------------------------------------

/// A 256 KiB / 1 MiB distinct payload seeded by `i` (distinct content so
/// it doesn't dedup away — each object must consume real device space).
fn distinct_payload(i: u32, size: usize) -> Vec<u8> {
    let mut buf = vec![0u8; size];
    for (j, b) in buf.iter_mut().enumerate() {
        *b = (j as u32)
            .wrapping_mul(2_654_435_761)
            .wrapping_add(i.wrapping_mul(40_503))
            .to_le_bytes()[0];
    }
    buf
}

#[given("a single-node cluster with a capped chunk device")]
async fn given_capped_cluster(w: &mut KisekiWorld) {
    let arc = acquire_cluster_enospc()
        .await
        .expect("failed to start capped single-node cluster");
    let guard = arc.lock_owned().await;
    w.cluster.cluster_guard = Some(guard);
    w.cluster.bucket = Some("default".to_owned());
}

#[when("distinct 1MB S3 objects are PUT until the chunk device is full")]
async fn when_put_until_full(w: &mut KisekiWorld) {
    let s3_base = cluster(w).node(1).s3_base.clone();
    let http = reqwest::Client::new();
    let mut saw_507 = false;
    let mut saw_500 = false;
    // 16 MiB device → ~16 × 1 MiB distinct PUTs fill it; cap the loop at
    // 64 so a non-enforcing build fails loudly instead of looping forever.
    for i in 0..64u32 {
        let body = distinct_payload(i, 1024 * 1024);
        let url = format!("{s3_base}/default/enospc-{i}");
        match http.put(&url).body(body).send().await {
            Ok(r) => {
                let code = r.status().as_u16();
                if code == 507 {
                    saw_507 = true;
                    break;
                }
                if code == 500 {
                    saw_500 = true;
                }
            }
            Err(_) => continue,
        }
    }
    w.cluster
        .name_index_state
        .insert("saw_507".to_owned(), saw_507.to_string());
    w.cluster
        .name_index_state
        .insert("saw_500".to_owned(), saw_500.to_string());
}

#[then("at least one PUT returns HTTP 507 Insufficient Storage")]
async fn then_saw_507(w: &mut KisekiWorld) {
    assert_eq!(
        w.cluster
            .name_index_state
            .get("saw_507")
            .map(String::as_str),
        Some("true"),
        "no 507 seen after filling the 16 MiB device — ENOSPC not mapped to InsufficientStorage",
    );
}

#[then("no PUT returns HTTP 500")]
async fn then_no_500(w: &mut KisekiWorld) {
    assert_ne!(
        w.cluster
            .name_index_state
            .get("saw_500")
            .map(String::as_str),
        Some("true"),
        "a PUT returned 500 — the device-full path regressed to the pre-#115 opaque 500",
    );
}

#[when("20 distinct and 20 identical 256KB S3 objects are written for capacity accounting")]
async fn when_capacity_writes(w: &mut KisekiWorld) {
    let s3_base = cluster(w).node(1).s3_base.clone();
    let http = reqwest::Client::new();
    const SZ: usize = 256 * 1024;
    for i in 0..20u32 {
        let _ = http
            .put(format!("{s3_base}/default/cap-distinct-{i}"))
            .body(distinct_payload(i, SZ))
            .send()
            .await;
    }
    // Identical content across all 20 → must dedup to one physical chunk.
    let identical = vec![0xABu8; SZ];
    for i in 0..20u32 {
        let _ = http
            .put(format!("{s3_base}/default/cap-ident-{i}"))
            .body(identical.clone())
            .send()
            .await;
    }
    // Let the 2s capacity refresher pick up the writes before we query.
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
}

#[then("the cluster capacity report shows non-zero used bytes")]
async fn then_capacity_used(w: &mut KisekiWorld) {
    let port = cluster(w).node(1).ports.metrics;
    let body = reqwest::get(format!("http://127.0.0.1:{port}/ui/api/cluster"))
        .await
        .expect("GET /ui/api/cluster")
        .text()
        .await
        .expect("read capacity body");
    let v: serde_json::Value = serde_json::from_str(&body).expect("parse capacity JSON");
    let used = v["aggregate"]["storage_used_bytes"].as_u64().unwrap_or(0);
    assert!(
        used > 0,
        "capacity used_bytes is 0 — the storage gauges are not live; body={body}",
    );
    w.cluster
        .name_index_state
        .insert("cap_body".to_owned(), body);
}

#[then("the cluster dedup ratio exceeds 1.0")]
async fn then_dedup_ratio(w: &mut KisekiWorld) {
    let body = w
        .cluster
        .name_index_state
        .get("cap_body")
        .cloned()
        .expect("capacity body must be fetched first");
    let v: serde_json::Value = serde_json::from_str(&body).expect("parse capacity JSON");
    let logical = v["aggregate"]["storage_logical_bytes"]
        .as_u64()
        .unwrap_or(0);
    let physical = v["aggregate"]["storage_physical_bytes"]
        .as_u64()
        .unwrap_or(0);
    assert!(
        physical > 0 && logical > physical,
        "dedup not observable: logical={logical} physical={physical} \
         (20 identical objects should dedup so logical > physical)",
    );
}

// ---------------------------------------------------------------------------
// I-A3 — cluster-admin audit visibility (Phase 18d)
//
// The cluster-admin surface authenticates a token, not a tenant, so every
// `?tenant=` audit query through it is an unattributable cross-tenant read.
// Refused unless the operator sets KISEKI_AUDIT_CROSS_TENANT_READ; the
// harness does not set it, so these steps observe the shipped default over
// real HTTP against a spawned server.
// ---------------------------------------------------------------------------

#[when(regex = r#"^the cluster admin queries the audit log scoped to tenant "([^"]*)"$"#)]
async fn when_admin_queries_tenant_audit(w: &mut KisekiWorld, tenant: String) {
    // Don't hold the cluster borrow across the await.
    let (url, http) = {
        let n1 = cluster(w).node(1);
        (
            n1.admin_url(&format!(
                "admin/audit/query?tenant={tenant}&local_only=true"
            )),
            n1.http.clone(),
        )
    };
    match http.get(&url).send().await {
        Ok(resp) => {
            w.last_http_status = Some(resp.status().as_u16());
            let body = resp.bytes().await.map(|b| b.to_vec()).unwrap_or_default();
            w.last_response = Some(body);
            w.last_error = None;
        }
        Err(e) => {
            w.last_http_status = None;
            w.last_error = Some(format!("audit query transport failure: {e}"));
        }
    }
}

#[then(regex = r"^the audit query is refused with HTTP (\d+)$")]
async fn then_audit_query_refused(w: &mut KisekiWorld, want: u16) {
    let got = w.last_http_status.unwrap_or_else(|| {
        panic!(
            "no HTTP status recorded — the audit query never reached the server: {:?}",
            w.last_error
        )
    });
    assert_eq!(
        got,
        want,
        "a cluster admin must not read tenant-scoped audit events (I-A3). \
         Body: {}",
        String::from_utf8_lossy(w.last_response.as_deref().unwrap_or(b""))
    );
}

#[then(regex = r#"^the refusal names the "([^"]*)" opt-in knob$"#)]
async fn then_refusal_names_knob(w: &mut KisekiWorld, knob: String) {
    // A refusal an operator cannot act on is a dead end, so the knob name
    // is part of the contract, not decoration.
    let body = String::from_utf8_lossy(w.last_response.as_deref().unwrap_or(b""));
    assert!(
        body.contains(&knob),
        "the refusal must name {knob} so the operator can act on it; got: {body}"
    );
}

#[then("a system-scoped audit query on the same node still succeeds")]
async fn then_system_audit_query_succeeds(w: &mut KisekiWorld) {
    // The discriminator: without this, an endpoint that refused or 500'd
    // every audit query would satisfy the refusal assertions above.
    let (url, http) = {
        let n1 = cluster(w).node(1);
        (
            n1.admin_url("admin/audit/query?local_only=true"),
            n1.http.clone(),
        )
    };
    let resp = http
        .get(&url)
        .send()
        .await
        .expect("system-scoped audit query transport failure");
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    assert!(
        status.is_success(),
        "the refusal must be scoped to tenant queries — a system-scoped \
         query must still work, got {status}: {body}"
    );
    assert!(
        body.contains("\"available\""),
        "expected an audit-query payload, got: {body}"
    );
}

/// I-A7: the same token, the shipped default.
#[then("without a tenant's approval the same node refuses the lists of projects, workloads and namespaces")]
async fn then_unapproved_lists_are_refused(w: &mut KisekiWorld) {
    let node = cluster(w).node(1);
    for kind in ["projects", "workloads", "namespaces"] {
        let (status, body) = admin_get(node, &format!("admin/tenants/{kind}")).await;
        assert_eq!(status, 403, "{kind}: {body}");
        assert!(body.to_string().contains("RequestAccess"), "{kind}: {body}");
    }
}

// ---------------------------------------------------------------------------
// ADR-057 §1 claim 2: admin-triggered chunk repair is audited.
//
// Replaces the parked `@library` claim in `chunk-storage.feature`, whose
// step did a local EC encode/decode round-trip and never called
// RepairChunk at all — so it passed whether or not any production path
// emitted an audit record. That is exactly the fabrication the parking
// comment documented.
//
// NETWORK depth: both the RepairChunk call (gRPC, data port) and the
// audit read (HTTP, metrics port) go to a spawned `kiseki-server`
// process. Kill the node and both fail.
//
// The audit read uses `local_only=true` deliberately: no peer fan-out,
// so an event found here was recorded by *this* node — the one that
// served the RPC. A fan-out read would pass even if the serving node
// recorded nothing and some other node had an unrelated event.
//
// Repair needs fabric peers (`runtime.rs`: the scrub scheduler is
// `None` when `fabric_peers` is empty, and RepairChunk then returns
// FAILED_PRECONDITION before reaching any emission), which is why
// these are multi-node scenarios rather than single-node.
// ---------------------------------------------------------------------------

/// I-A2: a cluster started with `KISEKI_AUDIT_CROSS_TENANT_READ`, the
/// operator opt-in without which tenant-scoped audit queries are refused.
#[given("a 3-node kiseki cluster with cross-tenant audit reads enabled")]
async fn given_3_node_audit_xread_cluster(w: &mut KisekiWorld) {
    let cluster_arc = crate::steps::cluster_harness::acquire_cluster_3_audit_xread()
        .await
        .expect("failed to start the audit cross-read 3-node cluster");
    let guard = cluster_arc.lock_owned().await;
    assert!(
        guard.leader_id().await.is_some(),
        "audit cross-read cluster has no elected leader",
    );
    w.cluster.cluster_guard = Some(guard);
    w.cluster.bucket = Some("default".to_owned());
}

/// I-A2: a cross-tenant read writes a tenant-scoped record of itself into
/// the read tenant's audit shard on the serving node.
#[when(regex = r"^the cluster admin reads the audit export for tenant (\S+) on node-(\d+)$")]
async fn when_admin_reads_tenant_export(w: &mut KisekiWorld, tenant: String, node_id: u64) {
    let guard = cluster(w);
    let _ = tenant_audit_events(guard.node(node_id), &tenant).await;
}

/// Tenant-scoped audit query through the admin surface (with fan-out).
async fn tenant_audit_events(
    node: &crate::steps::cluster_harness::NodeHandle,
    tenant: &str,
) -> Vec<serde_json::Value> {
    let url = node.admin_url(&format!("admin/audit/query?tenant={tenant}&limit=500"));
    // The opt-in takes effect only once its downgrade record has committed
    // (`metrics.rs`, retried every 5 s), so a fresh cluster refuses for a
    // while. Wait that out; a refusal that outlasts it is a failure.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let (status, body) = loop {
        let resp = node
            .http
            .get(&url)
            .send()
            .await
            .unwrap_or_else(|e| panic!("GET {url}: {e}"));
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        let pending = status == reqwest::StatusCode::FORBIDDEN
            && body.contains("KISEKI_AUDIT_CROSS_TENANT_READ");
        if !pending || std::time::Instant::now() >= deadline {
            break (status, body);
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    };
    assert!(
        status.is_success(),
        "tenant audit query {url} returned {status}: {body}"
    );
    let json: serde_json::Value =
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("not JSON ({e}): {body}"));
    json.get("events")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_else(|| panic!("no `events` array in {body}"))
}

fn names_tenant(e: &serde_json::Value, tenant: &str) -> bool {
    e.get("tenant_id")
        .map(|v| v.to_string().contains(tenant))
        .unwrap_or(false)
}

/// I-A2: tenant B's export holds no event of tenant A. The discriminator
/// step below shows tenant A's own export does hold it, so an export that
/// returned nothing at all cannot pass this scenario.
#[then(regex = r"^the audit export for tenant (\S+) on node-(\d+) holds no event of tenant (\S+)$")]
async fn then_export_excludes_other_tenant(
    w: &mut KisekiWorld,
    asked: String,
    node_id: u64,
    other: String,
) {
    let guard = cluster(w);
    let events = tenant_audit_events(guard.node(node_id), &asked).await;
    let leaked: Vec<&serde_json::Value> =
        events.iter().filter(|e| names_tenant(e, &other)).collect();
    assert!(
        leaked.is_empty(),
        "tenant {asked}'s audit export leaked {} event(s) of tenant {other} (I-A2): {leaked:?}",
        leaked.len(),
    );
}

#[then(regex = r"^the audit export for tenant (\S+) on node-(\d+) holds the record of that read$")]
async fn then_export_holds_own_read(w: &mut KisekiWorld, tenant: String, node_id: u64) {
    let guard = cluster(w);
    let events = tenant_audit_events(guard.node(node_id), &tenant).await;
    assert!(
        events.iter().any(|e| names_tenant(e, &tenant)
            && e.get("description")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|d| d.contains("read this tenant's audit events"))),
        "tenant {tenant}'s own export must hold the record of the earlier read: {events:?}",
    );
}

/// Read one node's own audit events via `/admin/audit/query`.
/// `node`'s audit events once `ready` holds of them, or after 10 s,
/// whichever is first. A background record commits through the replicated
/// audit group after the action returns (D29a 2d-3b/c), so a step that
/// reads right after the action polls the replica.
pub(crate) async fn audit_events_on_node_once(
    node: &crate::steps::cluster_harness::NodeHandle,
    ready: impl Fn(&[serde_json::Value]) -> bool,
) -> Vec<serde_json::Value> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let events = audit_events_on_node(node).await;
        if ready(&events) || std::time::Instant::now() >= deadline {
            return events;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

pub(crate) async fn audit_events_on_node(
    node: &crate::steps::cluster_harness::NodeHandle,
) -> Vec<serde_json::Value> {
    let url = node.admin_url("admin/audit/query?local_only=true&limit=500");
    let resp = node
        .http
        .get(&url)
        .send()
        .await
        .unwrap_or_else(|e| panic!("GET {url}: {e}"));
    let json: serde_json::Value = resp
        .json()
        .await
        .unwrap_or_else(|e| panic!("audit query response was not JSON: {e}"));
    assert_eq!(
        json.get("available").and_then(serde_json::Value::as_bool),
        Some(true),
        "node has no audit log wired — `available: false` means the \
         runtime never attached one, so this scenario cannot prove \
         anything: {json}",
    );
    json.get("events")
        .and_then(|e| e.as_array())
        .cloned()
        .unwrap_or_default()
}

/// The audit event whose description names `needle`, or `None`.
fn audit_event_naming(events: &[serde_json::Value], needle: &str) -> Option<serde_json::Value> {
    events
        .iter()
        .find(|e| {
            e.get("description")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|d| d.contains(needle))
        })
        .cloned()
}

#[when(regex = r"^the cluster admin triggers RepairChunk on node-(\d+) for the written chunk$")]
async fn when_admin_repair_written_chunk(w: &mut KisekiWorld, node_id: u64) {
    let etag = w
        .cluster
        .last_etag
        .clone()
        .expect("no etag — a PUT step must run before RepairChunk");
    let (port, chunk_hex) = {
        let guard = cluster(w);
        let chunks = crate::steps::multi_node::composition_chunks_any_node(guard, &etag).await;
        assert!(
            !chunks.is_empty(),
            "no chunks found for composition {etag} — the PUT must land first",
        );
        (guard.node(node_id).ports.grpc_data, chunks[0].clone())
    };

    // `repair_one_chunk` looks the chunk up in `cluster_chunk_state`,
    // which lands via Raft after the PUT acks (ADR-047 async-ack
    // visibility). Wait for it on the node that will serve the repair —
    // without this the step fails with "not found in cluster_chunk_state"
    // and would look like a missing-emission bug rather than a race.
    {
        let guard = cluster(w);
        let node = guard.node(node_id);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            let info = crate::steps::multi_node::inspect_chunk(node, &chunk_hex).await;
            if info.get("cluster_state").is_some_and(|v| !v.is_null()) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "chunk {chunk_hex} never appeared in node-{node_id}'s                  cluster_chunk_state within 15s, so RepairChunk cannot                  reach a repair decision",
            );
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }

    let mut client = admin_client_for_port(port).await;
    let resp = client
        .repair_chunk(tonic::Request::new(pb::AdminRepairChunkRequest {
            chunk_id_hex: chunk_hex.clone(),
        }))
        .await
        .unwrap_or_else(|e| {
            panic!(
                "RepairChunk for the written chunk {chunk_hex} on node-{node_id} \
                 should succeed on a cluster with fabric peers, got {}: {}",
                e.code(),
                e.message(),
            )
        })
        .into_inner();

    // `repair_id` is a fresh uuid per call, so matching the audit record
    // on it ties the record to *this* RPC — no count baseline needed, and
    // immune to anything an earlier scenario left in the shared cluster's
    // audit log.
    assert!(
        !resp.repair_id.is_empty(),
        "RepairChunk returned an empty repair_id, so the audit record \
         cannot be tied to this call",
    );
    w.cluster
        .name_index_state
        .insert("repair_id".to_owned(), resp.repair_id);
    w.cluster
        .name_index_state
        .insert("repair_chunk_hex".to_owned(), chunk_hex);
}

#[when(regex = r"^the cluster admin triggers RepairChunk on node-(\d+) for an unknown chunk$")]
async fn when_admin_repair_unknown_chunk(w: &mut KisekiWorld, node_id: u64) {
    // A random content address no PUT produced. Random rather than
    // fixed so a rerun against the same shared cluster cannot match an
    // earlier scenario's audit record.
    // Two v4 uuids give the 32 bytes a content address needs.
    let chunk_hex: String = {
        let a = uuid::Uuid::new_v4();
        let b = uuid::Uuid::new_v4();
        a.as_bytes()
            .iter()
            .chain(b.as_bytes().iter())
            .map(|byte| format!("{byte:02x}"))
            .collect()
    };
    let port = cluster(w).node(node_id).ports.grpc_data;

    let mut client = admin_client_for_port(port).await;
    let err = client
        .repair_chunk(tonic::Request::new(pb::AdminRepairChunkRequest {
            chunk_id_hex: chunk_hex.clone(),
        }))
        .await
        .err()
        .unwrap_or_else(|| {
            panic!(
                "RepairChunk reported success for chunk {chunk_hex}, which no \
                 PUT ever wrote — a repair of a nonexistent chunk must refuse, \
                 or the audit trail records repairs of chunks that do not exist",
            )
        });
    assert_eq!(
        err.code(),
        tonic::Code::NotFound,
        "unknown chunk should refuse with NOT_FOUND, got {}: {}",
        err.code(),
        err.message(),
    );
    w.cluster
        .name_index_state
        .insert("repair_chunk_hex".to_owned(), chunk_hex);
}

#[then(regex = r"^node-(\d+) records that repair in its audit log as accepted$")]
async fn then_audit_records_repair_accepted(w: &mut KisekiWorld, node_id: u64) {
    let repair_id = w
        .cluster
        .name_index_state
        .get("repair_id")
        .cloned()
        .expect("repair_id missing — the RepairChunk step must run first");
    let guard = cluster(w);
    let events = audit_events_on_node_once(guard.node(node_id), |e| {
        audit_event_naming(e, &repair_id).is_some()
    })
    .await;

    let event = audit_event_naming(&events, &repair_id).unwrap_or_else(|| {
        panic!(
            "no audit event names repair_id {repair_id} on node-{node_id}. \
             The repair succeeded, so the audit record is what is missing. \
             {} events present: {:?}",
            events.len(),
            events
                .iter()
                .filter_map(|e| e.get("description").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>(),
        )
    });

    assert_eq!(
        event.get("type").and_then(serde_json::Value::as_str),
        Some("AdminAction"),
        "repair should be recorded as AdminAction: {event}",
    );
    assert_eq!(
        event.get("actor").and_then(serde_json::Value::as_str),
        Some("storage-admin-rpc"),
        "repair should be attributed to the admin RPC surface: {event}",
    );
    let desc = event
        .get("description")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    assert!(
        desc.contains("accepted"),
        "a successful repair must be recorded as accepted, not as a \
         refusal (ADR-057 §2): {desc}",
    );

    // ADR-057 §4, end to end through a real server: before the central
    // stamp this was 0 on a fresh node and a log index after a restart,
    // so the event could not be ordered against anything.
    let wall_ms = event
        .get("wall_ms")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    assert!(
        wall_ms > 1_600_000_000_000,
        "audit event carries no real wall-clock time (wall_ms = {wall_ms}); \
         an unordered compliance record is not a compliance record",
    );
}

/// I-A1 (append-only, strictly increasing per shard): node-N's own audit
/// log returns every recorded event, earlier ones included, with strictly
/// increasing sequence numbers. The server's `AuditLog::append` takes the
/// next sequence from `audit_policy_kernel::next_audit_sequence`; a
/// sequence that repeats or goes backwards fails here.
#[then(
    regex = r"^node-(\d+)'s audit log holds both refused repairs in strictly increasing sequence order$"
)]
async fn then_audit_log_append_only(w: &mut KisekiWorld, node_id: u64) {
    let guard = cluster(w);
    let refused = |events: &[serde_json::Value]| {
        events
            .iter()
            .filter(|e| {
                e.get("type").and_then(serde_json::Value::as_str) == Some("AdminAction")
                    && e.get("description")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|d| d.contains("failed"))
            })
            .count()
    };
    let events = audit_events_on_node_once(guard.node(node_id), |e| refused(e) >= 2).await;
    let repairs = refused(&events);
    assert!(
        repairs >= 2,
        "node-{node_id}'s audit log must still hold both refused repairs \
         (append-only); found {repairs} in {events:?}",
    );
    let seqs: Vec<u64> = events
        .iter()
        .map(|e| {
            e.get("sequence")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_else(|| panic!("audit event without a sequence: {e}"))
        })
        .collect();
    assert!(
        seqs.windows(2).all(|p| p[0] < p[1]),
        "node-{node_id}'s audit sequences must strictly increase (I-A1), got {seqs:?}",
    );
}

/// D29a 2d-4: one refused repair per node, each chunk remembered under
/// `repair_chunk_hex_<n>`.
#[when(regex = r"^the cluster admin triggers RepairChunk for an unknown chunk on every node$")]
async fn when_admin_repair_unknown_on_every_node(w: &mut KisekiWorld) {
    let ids: Vec<u64> = cluster(w).nodes().map(|n| n.node_id).collect();
    for id in ids {
        when_admin_repair_unknown_chunk(w, id).await;
        let hex = w
            .cluster
            .name_index_state
            .get("repair_chunk_hex")
            .cloned()
            .expect("the repair step records its chunk");
        w.cluster
            .name_index_state
            .insert(format!("repair_chunk_hex_{id}"), hex);
    }
}

/// The per-node refused repairs remembered by the step above, by node id.
fn repairs_by_node(w: &KisekiWorld) -> Vec<(u64, String)> {
    let mut out: Vec<(u64, String)> = w
        .cluster
        .name_index_state
        .iter()
        .filter_map(|(k, v)| {
            k.strip_prefix("repair_chunk_hex_")
                .and_then(|id| id.parse().ok())
                .map(|id| (id, v.clone()))
        })
        .collect();
    out.sort();
    assert!(!out.is_empty(), "the every-node repair step must run first");
    out
}

/// D29a 2d-4: every replica holds every node's record, at one sequence
/// each, the same on every node. A per-node log fails the first half; a
/// replica that diverges fails the second.
#[then(regex = r"^every node's audit log holds all three refused repairs at the same sequences$")]
async fn then_every_replica_holds_every_repair(w: &mut KisekiWorld) {
    let repairs = repairs_by_node(w);
    let guard = cluster(w);
    let mut seen: Option<Vec<u64>> = None;
    let ids: Vec<u64> = guard.nodes().map(|n| n.node_id).collect();
    for node in ids {
        let events = audit_events_on_node_once(guard.node(node), |e| {
            repairs
                .iter()
                .all(|(_, hex)| audit_event_naming(e, hex).is_some())
        })
        .await;
        let seqs: Vec<u64> = repairs
            .iter()
            .map(|(by, hex)| {
                let matching: Vec<&serde_json::Value> = events
                    .iter()
                    .filter(|e| {
                        e.get("description")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|d| d.contains(hex.as_str()))
                    })
                    .collect();
                assert_eq!(
                    matching.len(),
                    1,
                    "node-{node}'s replica must hold node-{by}'s refused repair exactly once; \
                     found {} among {} events",
                    matching.len(),
                    events.len(),
                );
                matching[0]
                    .get("sequence")
                    .and_then(serde_json::Value::as_u64)
                    .expect("an audit event carries a sequence")
            })
            .collect();
        match &seen {
            None => seen = Some(seqs),
            Some(first) => assert_eq!(
                first, &seqs,
                "node-{node}'s replica holds the repairs at other sequences than the first node's"
            ),
        }
    }
}

/// D29a 2d-4 (D32c, D39e): each record carries the origin the audit leader
/// bound for the node that recorded it. In the loopback harness every node
/// shares 127.0.0.1, so a node's origin is its full Raft peer address.
#[then(regex = r"^each of those repairs carries the origin of the node that recorded it$")]
async fn then_each_repair_carries_its_origin(w: &mut KisekiWorld) {
    let repairs = repairs_by_node(w);
    let guard = cluster(w);
    let reader = guard.node(repairs[0].0);
    let events = audit_events_on_node_once(reader, |e| {
        repairs
            .iter()
            .all(|(_, hex)| audit_event_naming(e, hex).is_some())
    })
    .await;
    for (by, hex) in &repairs {
        let event = audit_event_naming(&events, hex)
            .unwrap_or_else(|| panic!("node-{by}'s refused repair is missing"));
        let expected = format!("127.0.0.1:{}", guard.node(*by).ports.raft);
        assert_eq!(
            event.get("origin_node").and_then(serde_json::Value::as_str),
            Some(expected.as_str()),
            "node-{by}'s repair carries the wrong origin: {event}",
        );
    }
}

#[then(regex = r"^node-(\d+) records that repair in its audit log as refused, not accepted$")]
async fn then_audit_records_repair_refused(w: &mut KisekiWorld, node_id: u64) {
    let chunk_hex = w
        .cluster
        .name_index_state
        .get("repair_chunk_hex")
        .cloned()
        .expect("repair_chunk_hex missing — the RepairChunk step must run first");
    let guard = cluster(w);
    let events = audit_events_on_node_once(guard.node(node_id), |e| {
        audit_event_naming(e, &chunk_hex).is_some()
    })
    .await;

    let event = audit_event_naming(&events, &chunk_hex).unwrap_or_else(|| {
        panic!(
            "no audit event names chunk {chunk_hex} on node-{node_id}. The \
             RPC refused with NOT_FOUND, so a refused admin action went \
             unrecorded — the case ADR-057 §2 exists to prevent.",
        )
    });

    assert_eq!(
        event.get("type").and_then(serde_json::Value::as_str),
        Some("AdminAction"),
        "a refused repair is still an admin action: {event}",
    );
    let desc = event
        .get("description")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    // The sharp assertion: §2 puts emission inside the same `Result` arm
    // as the outcome so a refusal cannot be recorded as an acceptance.
    // This is what a shared helper taking the outcome as an argument
    // would eventually get wrong.
    assert!(
        desc.contains("failed"),
        "a refused repair must be recorded as refused: {desc}",
    );
    assert!(
        !desc.contains("accepted"),
        "a refused repair was recorded as ACCEPTED — the audit trail now \
         claims a repair happened that did not: {desc}",
    );
}

/// ADR-035 §4: an aborted drain keeps the replacements it completed and
/// rolls none back, so a shard may hold more than RF voters; it never
/// holds fewer. Read from node-1's view of each shard.
#[then(regex = r"^every shard of the namespace keeps at least (\d+) voters, seen from node-1$")]
async fn then_every_shard_keeps_rf(w: &mut KisekiWorld, min_voters: usize) {
    let ids: Vec<String> = w
        .cluster
        .name_index_state
        .get("fwd_shard_ids")
        .expect("the namespace step must run first")
        .split(',')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    assert!(!ids.is_empty(), "the namespace step recorded no shard ids");
    let port = cluster(w).node(1).ports.metrics;
    let http = reqwest::Client::new();
    for sid in &ids {
        let url = format!("http://127.0.0.1:{port}/cluster/shards/{sid}/leader");
        let json: serde_json::Value = http
            .get(&url)
            .send()
            .await
            .expect("node-1 shard view")
            .json()
            .await
            .unwrap_or_default();
        let voters = json
            .get("voters")
            .and_then(|v| v.as_array())
            .map_or(0, Vec::len);
        assert!(
            voters >= min_voters,
            "shard {sid} fell below {min_voters} voters after the abort: {json}"
        );
    }
}

/// D28g stage 1 (ADR-026): every shard of the namespace has 3 voters, and
/// every other node of the cluster is a learner. Read from each shard's
/// leader view on every node, until it converges.
#[given(regex = r"^every shard of the namespace has (\d+) voters and the other nodes as learners$")]
#[then(regex = r"^every shard of the namespace has (\d+) voters and the other nodes as learners$")]
async fn then_every_shard_has_placed_voters(w: &mut KisekiWorld, want_voters: usize) {
    let ids: Vec<String> = w
        .cluster
        .name_index_state
        .get("fwd_shard_ids")
        .expect("the namespace step must run first")
        .split(',')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    assert!(!ids.is_empty(), "the namespace step recorded no shard ids");
    let ports: Vec<(u64, u16)> = {
        let g = cluster(w);
        g.nodes().map(|n| (n.node_id, n.ports.metrics)).collect()
    };
    let nodes = ports.len();
    let http = reqwest::Client::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let mut last = String::new();
        let mut ok = true;
        'check: for sid in &ids {
            for (nid, port) in &ports {
                let url = format!("http://127.0.0.1:{port}/cluster/shards/{sid}/leader");
                let json: serde_json::Value = match http.get(&url).send().await {
                    Ok(r) => r.json().await.unwrap_or_default(),
                    Err(e) => serde_json::json!({ "error": e.to_string() }),
                };
                let count = |k: &str| json.get(k).and_then(|v| v.as_array()).map_or(0, Vec::len);
                if count("voters") != want_voters || count("raft_members") != nodes {
                    last = format!("shard {sid} on node-{nid}: {json}");
                    ok = false;
                    break 'check;
                }
            }
        }
        if ok {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "shards did not converge to {want_voters} voters + learners on {nodes} nodes: {last}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

// ---------------------------------------------------------------------------
// D28e: durable retention holds (ADR-051 rev 2, Alternative C). A hold is
// placed through ControlService on the control-plane leader; while it is in
// force no node reclaims a deleted chunk, and once released the chunk goes.
// ---------------------------------------------------------------------------

#[given("a 3-node kiseki cluster whose chunk GC runs every second")]
async fn given_3_node_fast_gc(w: &mut KisekiWorld) {
    let cluster_arc = crate::steps::cluster_harness::acquire_cluster_3_fast_gc()
        .await
        .expect("failed to start 3-node fast-GC cluster");
    let guard = cluster_arc.lock_owned().await;
    assert!(guard.leader_id().await.is_some(), "no elected leader");
    w.cluster.cluster_guard = Some(guard);
    w.cluster.bucket = Some("default".to_owned());
    w.cluster.key = Some(crate::steps::multi_node::unique_key());
}

/// The control-plane leader, as node-1 sees it, once one is known.
async fn control_leader(guard: &crate::steps::cluster_harness::ClusterHarness) -> u64 {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if let Some(l) = get_json(guard.node(1), "admin/test/control/leader")
            .await
            .get("leader_id")
            .and_then(serde_json::Value::as_u64)
        {
            return l;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no control-plane leader within 30s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

async fn control_client(
    node: &crate::steps::cluster_harness::NodeHandle,
) -> kiseki_proto::v1::control_service_client::ControlServiceClient<Channel> {
    let url = format!("http://127.0.0.1:{}", node.ports.grpc_data);
    let channel = Endpoint::from_shared(url)
        .expect("control gRPC endpoint")
        .connect()
        .await
        .expect("connect ControlService");
    kiseki_proto::v1::control_service_client::ControlServiceClient::new(channel)
}

/// D28e: a follower forwards the hold to the control-plane leader and
/// acknowledges it only once every voter has it. Before 2026-12-19 a
/// follower refused with `Unavailable`.
#[when(
    regex = r#"^retention hold "([^"]+)" is placed on namespace "([^"]+)" through a control-plane follower$"#
)]
async fn when_hold_placed(w: &mut KisekiWorld, hold_id: String, ns: String) {
    let guard = cluster(w);
    let leader = control_leader(guard).await;
    let follower = guard
        .running_nodes()
        .map(|n| n.node_id)
        .find(|&n| n != leader)
        .expect("a node other than the control-plane leader");
    control_client(guard.node(follower))
        .await
        .set_retention_hold(pb::SetRetentionHoldRequest {
            hold_id,
            scope: Some(pb::set_retention_hold_request::Scope::NamespaceId(
                pb::NamespaceId { value: ns },
            )),
            ttl_seconds: 0,
            reason: "bdd".to_owned(),
        })
        .await
        .expect("SetRetentionHold on a follower must be forwarded and accepted");
}

/// `ControlService` on a control-plane follower, over mTLS with a cluster
/// admin certificate, at the follower's data listener.
async fn mtls_follower_control_client(
    guard: &crate::steps::cluster_harness::ClusterHarness,
) -> kiseki_proto::v1::control_service_client::ControlServiceClient<Channel> {
    mtls_follower_control_client_at(guard, |p| p.grpc_data).await
}

/// [`mtls_follower_control_client`] at the port `port_of` picks.
async fn mtls_follower_control_client_at(
    guard: &crate::steps::cluster_harness::ClusterHarness,
    port_of: fn(&crate::steps::ports::ServerPorts) -> u16,
) -> kiseki_proto::v1::control_service_client::ControlServiceClient<Channel> {
    let leader = control_leader(guard).await;
    let follower = guard
        .running_nodes()
        .map(|n| n.node_id)
        .find(|&n| n != leader)
        .expect("a node other than the control-plane leader");
    let certs = guard.mtls_certs().expect("an mTLS cluster");
    let port = port_of(&guard.node(follower).ports);
    mtls_control_client(certs, port, &certs.mint_admin_cert("ops-hold")).await
}

/// `ControlService` at `port`, over mTLS with `cert`.
async fn mtls_control_client(
    certs: &crate::steps::mtls_certs::MtlsCerts,
    port: u16,
    cert: &crate::steps::mtls_certs::TenantClientCert,
) -> kiseki_proto::v1::control_service_client::ControlServiceClient<Channel> {
    use tonic::transport::{Certificate, ClientTlsConfig, Identity};
    let tls = ClientTlsConfig::new()
        .ca_certificate(Certificate::from_pem(certs.ca_pem_text()))
        .identity(Identity::from_pem(&cert.cert_pem, &cert.key_pem))
        .domain_name("localhost");
    let url = format!("https://localhost:{port}");
    let channel = Endpoint::from_shared(url)
        .expect("control gRPC endpoint")
        .tls_config(tls)
        .expect("tls config")
        .connect()
        .await
        .expect("mTLS connect to ControlService");
    kiseki_proto::v1::control_service_client::ControlServiceClient::new(channel)
}

/// The tenant whose data the I-A7 scenario asks for.
const ASKED_TENANT: &str = "00000000-0000-0000-0000-0000000000a7";

/// I-T4 on one node: two requests, one granted and one denied. Answers
/// need the tenant's admin; the cluster admin only asks.
#[when("a cluster admin asks for a tenant's data twice and the tenant's admin grants one and denies the other")]
async fn when_access_asked_and_answered(w: &mut KisekiWorld) {
    let guard = cluster(w);
    let certs = guard.mtls_certs().expect("an mTLS cluster");
    let port = guard.node(1).ports.grpc_data;
    let mut admin = mtls_control_client(certs, port, &certs.mint_admin_cert("ops-ask")).await;
    let mut tenant =
        mtls_control_client(certs, port, &certs.mint_tenant_admin_cert(ASKED_TENANT)).await;
    let mut ids = Vec::new();
    for _ in 0..2 {
        ids.push(
            admin
                .request_access(pb::AccessRequest {
                    tenant_id: Some(pb::OrgId {
                        value: ASKED_TENANT.to_owned(),
                    }),
                    duration_hours: 2,
                    ..Default::default()
                })
                .await
                .expect("RequestAccess")
                .into_inner()
                .request_id,
        );
    }
    tenant
        .approve_access(pb::ApproveAccessRequest {
            request_id: ids[0].clone(),
            ..Default::default()
        })
        .await
        .expect("ApproveAccess");
    tenant
        .deny_access(pb::DenyAccessRequest {
            request_id: ids[1].clone(),
            reason: "not needed".to_owned(),
            ..Default::default()
        })
        .await
        .expect("DenyAccess");
    w.cluster.access_request_ids = ids;
}

#[given("two tenants with a project each on node-3")]
async fn given_two_tenants_with_projects(w: &mut KisekiWorld) {
    let mut made = Vec::new();
    {
        let guard = cluster(w);
        let certs = guard.mtls_certs().expect("an mTLS cluster");
        let port = guard.node(3).ports.grpc_data;
        let mut admin = mtls_control_client(certs, port, &certs.mint_admin_cert("ops-read")).await;
        for name in ["read-a", "read-b"] {
            let org = admin
                .create_organization(pb::CreateOrganizationRequest {
                    name: name.to_owned(),
                    ..Default::default()
                })
                .await
                .expect("CreateOrganization")
                .into_inner()
                .org_id
                .expect("org id");
            let project = admin
                .create_project(pb::CreateProjectRequest {
                    org_id: Some(org.clone()),
                    name: format!("{name}-project"),
                    ..Default::default()
                })
                .await
                .expect("CreateProject")
                .into_inner()
                .project_id
                .expect("project id");
            made.push((org.value, project.value));
        }
    }
    w.cluster.tenant_projects = made;
}

/// The ids kept: the first tenant's granted and denied requests, then the
/// second tenant's granted one.
#[when("a cluster admin asks on node-1 for access to both, and on node-2 the first tenant grants one request and denies another and the second tenant grants its own")]
async fn when_asked_on_one_and_answered_on_two(w: &mut KisekiWorld) {
    let tenants = w.cluster.tenant_projects.clone();
    let mut ids = Vec::new();
    {
        let guard = cluster(w);
        let certs = guard.mtls_certs().expect("an mTLS cluster");
        let asks_at = guard.node(1).ports.grpc_data;
        let answers_at = guard.node(2).ports.grpc_data;
        let ops = certs.mint_admin_cert("ops-read");
        let mut admin = mtls_control_client(certs, asks_at, &ops).await;
        for (tenant, grant) in [(0, true), (0, false), (1, true)] {
            let org = &tenants[tenant].0;
            let id = admin
                .request_access(pb::AccessRequest {
                    tenant_id: Some(pb::OrgId { value: org.clone() }),
                    duration_hours: 1,
                    ..Default::default()
                })
                .await
                .expect("RequestAccess")
                .into_inner()
                .request_id;
            let cert = certs.mint_tenant_admin_cert(org);
            let mut tenant = mtls_control_client(certs, answers_at, &cert).await;
            // Node 2 may not have applied the request yet; it then says
            // NOT_FOUND.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let request_id = id.clone();
                let answered = if grant {
                    let ask = pb::ApproveAccessRequest {
                        request_id,
                        ..Default::default()
                    };
                    tenant.approve_access(ask).await.map(|_| ())
                } else {
                    let ask = pb::DenyAccessRequest {
                        request_id,
                        ..Default::default()
                    };
                    tenant.deny_access(ask).await.map(|_| ())
                };
                match answered {
                    Ok(()) => break,
                    Err(s)
                        if s.code() == tonic::Code::NotFound
                            && std::time::Instant::now() < deadline =>
                    {
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                    Err(s) => panic!("the answer on node-2: {s:?}"),
                }
            }
            ids.push(id);
        }
    }
    w.cluster.access_request_ids = ids;
}

async fn admin_get(
    node: &crate::steps::cluster_harness::NodeHandle,
    path: &str,
) -> (u16, serde_json::Value) {
    let url = node.admin_url(path);
    let resp = node
        .http
        .get(&url)
        .send()
        .await
        .unwrap_or_else(|e| panic!("GET {url}: {e}"));
    let status = resp.status().as_u16();
    let body = resp.json().await.unwrap_or(serde_json::Value::Null);
    (status, body)
}

#[then("node-3 shows the first tenant's project, and only that, under the first tenant's approval")]
async fn then_node_3_shows_the_project(w: &mut KisekiWorld) {
    let granted = w.cluster.access_request_ids[0].clone();
    let project = w.cluster.tenant_projects[0].1.clone();
    let node = cluster(w).node(3);
    let list = format!("admin/tenants/projects?access_request={granted}");
    // The approval was committed through node 2; node 3 refuses until it
    // has applied it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let body = loop {
        let (status, body) = admin_get(node, &list).await;
        if status == 200 {
            break body;
        }
        assert!(
            status == 403 && std::time::Instant::now() < deadline,
            "node-3 under the approval: {status} {body}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    let ids: Vec<&str> = body["projects"]
        .as_array()
        .expect("projects")
        .iter()
        .filter_map(|p| p["id"].as_str())
        .collect();
    assert_eq!(ids, [project.as_str()], "{body}");
    let one = format!("admin/tenants/describe?id={project}&access_request={granted}");
    let (status, body) = admin_get(node, &one).await;
    assert_eq!(
        (status, body["id"].as_str()),
        (200, Some(&*project)),
        "{body}"
    );
}

#[then("node-3 refuses the denied request and answers the first tenant's project as missing under the second tenant's approval")]
async fn then_node_3_refuses_the_others(w: &mut KisekiWorld) {
    let ids = w.cluster.access_request_ids.clone();
    let tenants = w.cluster.tenant_projects.clone();
    let node = cluster(w).node(3);
    let (status, body) = admin_get(
        node,
        &format!("admin/tenants/projects?access_request={}", ids[1]),
    )
    .await;
    assert_eq!(status, 403, "a denied request: {body}");
    // The second approval works for its own tenant, so what follows is a
    // refusal by tenant and not by lag.
    let read = |project: &str| {
        let path = format!(
            "admin/tenants/describe?id={project}&access_request={}",
            ids[2]
        );
        async move { admin_get(node, &path).await }
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while read(&tenants[1].1).await.0 != 200 {
        assert!(
            std::time::Instant::now() < deadline,
            "node-3 never took the second tenant's approval"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let (status, body) = read(&tenants[0].1).await;
    assert_eq!(status, 404, "another tenant's project: {body}");
}

#[then("every node's audit log holds the one permitted list and the one permitted read in the first tenant's trail")]
async fn then_reads_recorded_on_every_node(w: &mut KisekiWorld) {
    let granted = w.cluster.access_request_ids[0].clone();
    let (org, project) = w.cluster.tenant_projects[0].clone();
    let basis = format!("(access request {granted} by \"CN=ops-read\", approved by the tenant)");
    let want = [
        format!("cluster-admin read the projects list {basis}"),
        format!("cluster-admin read project \"{project}\" {basis}"),
    ];
    for node in cluster(w).nodes() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let got: Vec<String> = tenant_audit_events_on_node(node, &org)
                .await
                .iter()
                .filter_map(|e| e["description"].as_str())
                .filter(|d| d.starts_with("cluster-admin read") && !d.contains("audit events"))
                .map(str::to_owned)
                .collect();
            if got == want {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "I-A7: node-{} holds {got:?}, not {want:?}",
                node.node_id
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
}

/// Node 3 replays or installs the control-plane state; nothing else tells it.
#[then("after a restart node-3 still accepts the approval and refuses the denied request")]
async fn then_approval_survives_a_restart(w: &mut KisekiWorld) {
    let ids = w.cluster.access_request_ids.clone();
    crate::steps::multi_node::cluster_mut(w)
        .restart_node(3)
        .await
        .unwrap_or_else(|e| panic!("restart node-3: {e}"));
    let node = cluster(w).node(3);
    let list = |id: &str| format!("admin/tenants/projects?access_request={id}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let (status, body) = admin_get(node, &list(&ids[0])).await;
        if status == 200 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the approval after a restart: {status} {body}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    let (status, body) = admin_get(node, &list(&ids[1])).await;
    assert_eq!(status, 403, "a denied request after a restart: {body}");
}

#[when("the cluster admin registers a peer site and enters and leaves maintenance mode")]
async fn when_peer_and_maintenance(w: &mut KisekiWorld) {
    let guard = cluster(w);
    let certs = guard.mtls_certs().expect("an mTLS cluster");
    let port = guard.node(1).ports.grpc_data;
    let mut admin = mtls_control_client(certs, port, &certs.mint_admin_cert("ops-ask")).await;
    admin
        .register_peer(pb::RegisterPeerRequest {
            site_name: "site-b".to_owned(),
            endpoint: "https://site-b.example:9000".to_owned(),
        })
        .await
        .expect("RegisterPeer");
    for enabled in [true, false] {
        admin
            .set_maintenance_mode(pb::SetMaintenanceModeRequest {
                enabled,
                ..Default::default()
            })
            .await
            .expect("SetMaintenanceMode");
    }
}

/// I-A7 on every replica: `requested`, then `applied`, in the right trail
/// and by the caller its certificate names.
#[then("every node's audit log records the access steps in the tenant's trail and the rest in the system trail, each requested and then applied")]
async fn then_control_actions_recorded(w: &mut KisekiWorld) {
    let ids = w.cluster.access_request_ids.clone();
    let tenant_admin = format!("tenant {ASKED_TENANT} admin CN=tenant-admin");
    let of_tenant: [(&str, String); 4] = [
        (
            "CN=ops-ask",
            format!("RequestAccess {} to Tenant \"\" (ReadOnly, 2 h)", ids[0]),
        ),
        (
            "CN=ops-ask",
            format!("RequestAccess {} to Tenant \"\" (ReadOnly, 2 h)", ids[1]),
        ),
        (
            &tenant_admin,
            format!("ApproveAccess {} of \"CN=ops-ask\"", ids[0]),
        ),
        (
            &tenant_admin,
            format!(
                "DenyAccess {} of \"CN=ops-ask\" (reason \"not needed\")",
                ids[1]
            ),
        ),
    ];
    let of_system = [
        "RegisterPeer \"site-b\" at \"https://site-b.example:9000\"".to_owned(),
        "SetMaintenanceMode enabled=true".to_owned(),
        "SetMaintenanceMode enabled=false".to_owned(),
    ]
    .map(|a| ("CN=ops-ask", a));
    let missing = |events: &[serde_json::Value], actions: &[(&str, String)]| -> Vec<String> {
        let at = |actor: &str, text: String| {
            let is = |e: &serde_json::Value, k: &str, v: &str| {
                e.get(k).and_then(serde_json::Value::as_str) == Some(v)
            };
            events
                .iter()
                .find(|e| is(e, "description", &text) && is(e, "actor", actor))
                .and_then(|e| e.get("sequence")?.as_u64())
        };
        actions
            .iter()
            .filter(|(who, a)| {
                let r = at(who, format!("{a}: requested"));
                let d = at(who, format!("{a}: applied"));
                !matches!((r, d), (Some(r), Some(d)) if r < d)
            })
            .map(|(who, a)| format!("{a} by {who}"))
            .collect()
    };
    for node in cluster(w).nodes() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let mut left = missing(
                &tenant_audit_events_on_node(node, ASKED_TENANT).await,
                &of_tenant,
            );
            left.extend(missing(&audit_events_on_node(node).await, &of_system));
            if left.is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "I-A7: node-{} lacks a requested and applied record of {left:?}",
                node.node_id
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
}

fn note_failure(w: &mut KisekiWorld, what: &str, r: Result<(), tonic::Status>) {
    if let Err(s) = r {
        let prior = w.cluster.last_error.take().unwrap_or_default();
        w.cluster.last_error = Some(format!("{prior}{what}: {s:?}\n"));
    }
}

#[when(
    regex = r#"^a cluster admin places retention hold "([^"]+)" on namespace "([^"]+)" through a control-plane follower over mTLS$"#
)]
async fn when_mtls_hold_placed(w: &mut KisekiWorld, hold_id: String, ns: String) {
    w.cluster.last_error = None;
    let r = mtls_follower_control_client(cluster(w))
        .await
        .set_retention_hold(pb::SetRetentionHoldRequest {
            hold_id,
            scope: Some(pb::set_retention_hold_request::Scope::NamespaceId(
                pb::NamespaceId { value: ns },
            )),
            ttl_seconds: 0,
            reason: "bdd mTLS forwarding".to_owned(),
        })
        .await
        .map(|_| ());
    note_failure(w, "SetRetentionHold", r);
}

#[when(
    regex = r#"^the cluster admin releases retention hold "([^"]+)" through a control-plane follower over mTLS$"#
)]
async fn when_mtls_hold_released(w: &mut KisekiWorld, hold_id: String) {
    let r = mtls_follower_control_client(cluster(w))
        .await
        .release_retention_hold(pb::ReleaseRetentionHoldRequest { hold_id })
        .await
        .map(|_| ());
    note_failure(w, "ReleaseRetentionHold", r);
}

#[given("a 3-node mTLS kiseki cluster with management listeners")]
async fn given_3_node_mtls_mgmt(w: &mut KisekiWorld) {
    let arc = crate::steps::cluster_harness::acquire_cluster_3_mtls_mgmt()
        .await
        .expect("start the 3-node mTLS cluster with management listeners");
    let guard = arc.lock_owned().await;
    assert!(guard.leader_id().await.is_some(), "no elected leader");
    w.cluster.cluster_guard = Some(guard);
}

/// D38b S1 review F1: with management listeners, a follower forwards to
/// the leader's management listener (`KISEKI_MGMT_PEERS`). Before the fix
/// it dialled the leader's data port, which no longer serves
/// `StorageAdminService`, and the forward failed `UNIMPLEMENTED`.
#[when(
    regex = r#"^a cluster admin places retention hold "([^"]+)" on namespace "([^"]+)" through a control-plane follower's management listener$"#
)]
async fn when_mgmt_hold_placed(w: &mut KisekiWorld, hold_id: String, ns: String) {
    w.cluster.last_error = None;
    let r = mtls_follower_control_client_at(cluster(w), |p| p.grpc_mgmt)
        .await
        .set_retention_hold(pb::SetRetentionHoldRequest {
            hold_id,
            scope: Some(pb::set_retention_hold_request::Scope::NamespaceId(
                pb::NamespaceId { value: ns },
            )),
            ttl_seconds: 0,
            reason: "bdd management-plane forwarding".to_owned(),
        })
        .await
        .map(|_| ());
    note_failure(w, "SetRetentionHold", r);
}

#[when(
    regex = r#"^the cluster admin releases retention hold "([^"]+)" through a control-plane follower's management listener$"#
)]
async fn when_mgmt_hold_released(w: &mut KisekiWorld, hold_id: String) {
    let r = mtls_follower_control_client_at(cluster(w), |p| p.grpc_mgmt)
        .await
        .release_retention_hold(pb::ReleaseRetentionHoldRequest { hold_id })
        .await
        .map(|_| ());
    note_failure(w, "ReleaseRetentionHold", r);
}

#[then("both forwarded hold commands were acknowledged")]
async fn then_both_forwarded_acked(w: &mut KisekiWorld) {
    assert!(
        w.cluster.last_error.is_none(),
        "a follower must forward each hold command to the control-plane leader \
         over mTLS and acknowledge it:\n{}",
        w.cluster.last_error.as_deref().unwrap_or_default()
    );
}

/// I-A7: the follower commits `requested` before the hold changes and the
/// outcome after, through the replicated audit log, so every replica holds
/// all four records, in order, as policy changes by an authenticated admin.
#[then(
    regex = r#"^every node's audit log records retention hold "([^"]+)" placed and released as policy changes in the owning tenant's trail$"#
)]
async fn then_hold_recorded_everywhere(w: &mut KisekiWorld, hold_id: String) {
    let expected = [
        format!("SetRetentionHold {hold_id} on namespace default (ttl 0s"),
        format!("ReleaseRetentionHold {hold_id} on namespace default: requested"),
        format!("ReleaseRetentionHold {hold_id} on namespace default: applied"),
        format!("relayed: SetRetentionHold(id={hold_id})"),
        format!("relayed: ReleaseRetentionHold(id={hold_id})"),
    ];
    // The bootstrap tenant owns "default".
    let owner = uuid::Uuid::from_u128(1).to_string();
    let guard = cluster(w);
    for node in guard.running_nodes() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let events = loop {
            let ev = tenant_audit_events_on_node(node, &owner).await;
            let all = expected
                .iter()
                .all(|needle| audit_event_naming(&ev, needle).is_some());
            if all || std::time::Instant::now() >= deadline {
                break ev;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        };
        for relay in &expected[3..] {
            let e = audit_event_naming(&events, relay)
                .unwrap_or_else(|| panic!("node-{}: no {relay:?}: {events:#?}", node.node_id));
            let actor = e.get("actor").and_then(serde_json::Value::as_str);
            assert!(
                actor.is_some_and(|a| a.starts_with("fabric/")),
                "node-{}: a relay names the forwarding node: {e}",
                node.node_id
            );
        }
        let holds: Vec<&serde_json::Value> = events
            .iter()
            .filter(|e| {
                e.get("description")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|d| d.contains(&format!("RetentionHold {hold_id} ")))
            })
            .collect();
        let descriptions: Vec<&str> = holds
            .iter()
            .filter_map(|e| e.get("description").and_then(serde_json::Value::as_str))
            .collect();
        assert_eq!(
            holds.len(),
            4,
            "node-{}: expected the hold's requested and applied records for \
             both the placement and the release, got {descriptions:#?}",
            node.node_id
        );
        let order: Vec<bool> = descriptions
            .iter()
            .map(|d| d.ends_with(": requested"))
            .collect();
        assert_eq!(
            order,
            [true, false, true, false],
            "node-{}: each command's request must precede its outcome: {descriptions:#?}",
            node.node_id
        );
        assert!(
            descriptions[0].starts_with("SetRetentionHold")
                && descriptions[1].ends_with(": applied")
                && descriptions[2].starts_with("ReleaseRetentionHold")
                && descriptions[3].ends_with(": applied"),
            "node-{}: placement, then release, each applied: {descriptions:#?}",
            node.node_id
        );
        for e in &holds {
            assert_eq!(
                e.get("type").and_then(serde_json::Value::as_str),
                Some("PolicyChange"),
                "node-{}: {e}",
                node.node_id
            );
            let actor = e
                .get("actor")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            assert!(
                actor.starts_with("CN="),
                "node-{}: the actor must be the admin certificate's identity, got {actor:?}",
                node.node_id
            );
        }
    }
}

#[when(regex = r#"^retention hold "([^"]+)" is released through the control-plane leader$"#)]
async fn when_hold_released(w: &mut KisekiWorld, hold_id: String) {
    let guard = cluster(w);
    let leader = control_leader(guard).await;
    control_client(guard.node(leader))
        .await
        .release_retention_hold(pb::ReleaseRetentionHoldRequest { hold_id })
        .await
        .expect("ReleaseRetentionHold must be accepted");
}

#[when("the composition's chunks are recorded")]
async fn when_chunks_recorded(w: &mut KisekiWorld) {
    let etag = w.cluster.last_etag.clone().expect("etag missing");
    let chunks = crate::steps::multi_node::composition_chunks_any_node(cluster(w), &etag).await;
    assert!(!chunks.is_empty(), "no chunks for composition {etag}");
    w.cluster.recorded_chunks = chunks;
    let (chunks, holders) = nodes_holding_chunks_by_id(w).await;
    assert_eq!(
        holders,
        vec![1, 2, 3],
        "before the delete every node must hold the chunk ({chunks:?})"
    );
}

#[then(regex = r"^after (\d+) seconds every node still holds the chunk$")]
async fn then_every_node_still_holds(w: &mut KisekiWorld, secs: u64) {
    tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
    let (chunks, holders) = nodes_holding_chunks_by_id(w).await;
    assert_eq!(
        holders,
        vec![1, 2, 3],
        "a retention hold is in force, yet a node reclaimed the deleted chunk \
         {chunks:?} (ADR-051 rev 2 Alternative C)"
    );
}

#[then(regex = r"^within (\d+) seconds node-1 no longer holds the chunk$")]
async fn then_node1_reclaims(w: &mut KisekiWorld, secs: u64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        let (chunks, holders) = nodes_holding_chunks_by_id(w).await;
        if !holders.contains(&1) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the hold is released, yet node-1 still holds the deleted chunk \
             {chunks:?} after {secs}s (holders {holders:?})"
        );
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// As [`nodes_holding_chunks`], over the chunk ids recorded before the
/// delete (the composition is gone after it).
async fn nodes_holding_chunks_by_id(w: &KisekiWorld) -> (Vec<String>, Vec<u64>) {
    let chunks = w.cluster.recorded_chunks.clone();
    assert!(!chunks.is_empty(), "record the chunks before the delete");
    let guard = cluster(w);
    let mut holders = Vec::new();
    for node in guard.nodes() {
        let mut has = false;
        for c in &chunks {
            let v = get_json(node, &format!("admin/test/chunk/{c}")).await;
            let local = v
                .get("has_chunk_local")
                .and_then(serde_json::Value::as_bool)
                == Some(true);
            let frags = v
                .get("fragments_local")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|a| !a.is_empty());
            has |= local || frags;
        }
        if has {
            holders.push(node.node_id);
        }
    }
    (chunks, holders)
}

/// ADR-035: an Evicted node serves no traffic. The node sees its own
/// eviction in the replicated control state and its process exits.
#[then(regex = r"^node-(\d+)'s server process exits on its own$")]
async fn then_evicted_node_exits(w: &mut KisekiWorld, node_id: u64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let status = {
            let guard = crate::steps::multi_node::cluster_mut(w);
            guard.node_mut(node_id).process.try_wait()
        };
        match status {
            Ok(Some(st)) => {
                assert!(st.success(), "node-{node_id} exited with {st}, not cleanly");
                return;
            }
            Ok(None) => {}
            Err(e) => panic!("node-{node_id} liveness probe failed: {e}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "node-{node_id} still running 30s after its eviction"
        );
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

/// I-V3 (adversary F2): a voter is removed only after its intent store
/// was sealed, so it acks nothing its removal would strand. The seal is a
/// durable marker beside each sealed store (`<shard>/intents.sealed`);
/// the drained node voted in at least one shard, so at least one exists.
#[then(regex = r"^node-(\d+)'s intent stores were sealed before its removal$")]
async fn then_drained_node_intents_sealed(w: &mut KisekiWorld, node_id: u64) {
    fn markers(dir: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                markers(&p, found);
            } else if p.file_name().is_some_and(|n| n == "intents.sealed") {
                found.push(p);
            }
        }
    }
    let dir = {
        let guard = crate::steps::multi_node::cluster_mut(w);
        guard.node_mut(node_id).data_dir.path().to_path_buf()
    };
    let mut found = Vec::new();
    markers(&dir, &mut found);
    assert!(
        !found.is_empty(),
        "node-{node_id} was removed as a voter without a sealed intent store under {}",
        dir.display()
    );
}

// ---------------------------------------------------------------------------
// The deployment profile is per cluster (owner decision, 2026-12-19).
// ---------------------------------------------------------------------------

#[when(regex = r"^node-(\d+) is restarted with KISEKI_PROFILE=(\w+)$")]
async fn when_node_restarted_with_profile(w: &mut KisekiWorld, node_id: u64, profile: String) {
    crate::steps::multi_node::cluster_mut(w)
        .restart_node_with_profile(node_id, &profile)
        .unwrap_or_else(|e| panic!("restart node-{node_id} with profile {profile}: {e}"));
}

/// S3b review F4: the restarted node stopped on the cluster profile rule,
/// not on another startup refusal (D26c-i mlock, D26c-ii keygroup profile,
/// D38b S3b peers). Reads the output `restart_node_with_profile` captured.
#[then(regex = r"^node-(\d+)'s output names the cluster profile rule$")]
async fn then_output_names_cluster_profile_rule(w: &mut KisekiWorld, node_id: u64) {
    let path = {
        let guard = crate::steps::multi_node::cluster_mut(w);
        crate::steps::cluster_harness::profile_restart_log(guard.node_mut(node_id).data_dir.path())
    };
    let out =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    assert!(
        out.contains("may not run a different profile from its cluster"),
        "node-{node_id} stopped, but not on the cluster profile rule:\n{out}"
    );
}

#[then(regex = r"^node-(\d+)'s server process exits with a failure$")]
async fn then_node_exits_with_failure(w: &mut KisekiWorld, node_id: u64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let status = {
            let guard = crate::steps::multi_node::cluster_mut(w);
            guard.node_mut(node_id).process.try_wait()
        };
        match status {
            Ok(Some(st)) => {
                assert!(
                    !st.success(),
                    "node-{node_id} exited cleanly ({st}), not with a failure"
                );
                return;
            }
            Ok(None) => {}
            Err(e) => panic!("node-{node_id} liveness probe failed: {e}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "node-{node_id} is still running 60 s after starting with another profile"
        );
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

#[then(regex = r"^node-(\d+) restarted with the cluster's profile rejoins the cluster$")]
async fn then_node_rejoins_with_cluster_profile(w: &mut KisekiWorld, node_id: u64) {
    let guard = crate::steps::multi_node::cluster_mut(w);
    guard
        .restart_node(node_id)
        .await
        .unwrap_or_else(|e| panic!("restart node-{node_id}: {e}"));
    assert!(
        guard.leader_id().await.is_some(),
        "no leader after node-{node_id} rejoined"
    );
}
