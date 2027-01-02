#![allow(clippy::unwrap_used, clippy::expect_used)]
//! ADR-047 R3-13: two cluster admins force a dead node out, with `kiseki-admin`.

use std::time::{Duration, Instant};

use cucumber::{given, then, when};
use serde_json::Value;

use super::cluster_harness::ClusterHarness;
use super::multi_node::default_shard_status;
use super::multi_node_admin::audit_events_on_node;
use super::s3_keys::{admin_with, cluster};
use crate::KisekiWorld;

const REQUEST: &str = "forced_removal";

/// `kiseki-admin drain force <args>` as the cluster admin `name`.
fn force(w: &KisekiWorld, name: &str, args: &[&str]) -> Result<Value, String> {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let args = [&["drain", "force"], args].concat();
    admin_with(w, &certs.mint_admin_cert(name), 0, &args)
}

fn number(w: &KisekiWorld) -> String {
    let asked: Value = serde_json::from_str(&w.cluster.name_index_state[REQUEST]).unwrap();
    asked["number"].to_string()
}

async fn is_a_voter(w: &KisekiWorld, node: u64) -> bool {
    let status = default_shard_status(w, 1).await;
    let voters = status["voters"].as_array().expect("voters");
    assert!(!voters.is_empty(), "{status}");
    voters.contains(&node.into())
}

#[given(regex = r"^a ([45])-node mTLS kiseki cluster of its own$")]
async fn given_a_cluster(w: &mut KisekiWorld, nodes: u64) {
    let cluster = ClusterHarness::start_mtls(nodes).await;
    let cluster = cluster.expect("a cluster");
    let cluster = std::sync::Arc::new(tokio::sync::Mutex::new(cluster));
    w.cluster.cluster_guard = Some(cluster.lock_owned().await);
}

#[given(regex = r"^node-(\d+) is dead and node-(\d+) is away$")]
async fn given_dead_and_away(w: &mut KisekiWorld, dead: u64, away: u64) {
    let cluster = w.cluster.cluster_guard.as_mut().expect("a cluster");
    for node in [dead, away] {
        cluster.kill_node(node).await.expect("killed");
    }
}

#[when(regex = r#"^the cluster admin "([^"]+)" asks to force node-(\d+) out$"#)]
async fn when_asked(w: &mut KisekiWorld, name: String, node: u64) {
    let node = node.to_string();
    // Until the shards have leaders again, there is nothing to show.
    let deadline = Instant::now() + Duration::from_secs(60);
    let asked = loop {
        let asked = force(w, &name, &[&node, "--reason", "its board is burnt"]);
        match asked {
            Ok(asked) => break asked,
            Err(e) => assert!(Instant::now() < deadline, "{e}"),
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    let state = &mut w.cluster.name_index_state;
    state.insert(REQUEST.to_owned(), asked.to_string());
}

#[then(regex = r"^the request shows that node-(\d+) does not answer$")]
async fn then_shown(w: &mut KisekiWorld, away: u64) {
    let all = force(w, "carol", &["status"]).expect("the requests");
    let asked: Value = serde_json::from_str(&w.cluster.name_index_state[REQUEST]).unwrap();
    assert_eq!(all, serde_json::json!([asked]), "everybody sees the same");
    let shards = asked["shards"].as_array().expect("shards");
    let bootstrap = uuid::Uuid::from_u128(1).to_string();
    let shown = shards.iter().find(|s| s["shard_id"] == bootstrap.as_str());
    let shown = shown.unwrap_or_else(|| panic!("the bootstrap shard: {asked}"));
    assert_eq!(shown["silent"], serde_json::json!([away]), "{asked}");
}

#[then(regex = r#"^the cluster admin "([^"]+)" may not approve it$"#)]
async fn then_not_by_the_same(w: &mut KisekiWorld, name: String) {
    let refused = force(w, &name, &["approve", &number(w), "--yes"]);
    let refused = refused.expect_err("one admin is not two");
    assert!(refused.contains("another"), "{refused}");
}

#[then(regex = r"^node-(\d+) is still a voter of the bootstrap shard$")]
async fn then_still_a_voter(w: &mut KisekiWorld, node: u64) {
    assert!(is_a_voter(w, node).await);
}

#[when(regex = r#"^the cluster admin "([^"]+)" approves the request$"#)]
async fn when_approved(w: &mut KisekiWorld, name: String) {
    let answered = force(w, &name, &["approve", &number(w), "--yes"]);
    answered.expect("approved");
}

#[then(regex = r"^within (\d+) seconds node-(\d+) is no voter of the bootstrap shard$")]
async fn then_no_voter(w: &mut KisekiWorld, secs: u64, node: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while is_a_voter(w, node).await {
        let all = force(w, "carol", &["status"]);
        assert!(Instant::now() < deadline, "still a voter: {all:?}");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[then(regex = r#"^the audit log names "([^"]+)" and "([^"]+)" before and after the removal$"#)]
async fn then_audited(w: &mut KisekiWorld, one: String, other: String) {
    let names = |text: &str| text.contains(&one) && text.contains(&other);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let mut seen = Vec::new();
        for node in cluster(w).running_nodes() {
            for event in audit_events_on_node(node).await {
                let text = event["description"].as_str().unwrap_or_default().to_owned();
                if text.contains("forced out") && names(&text) {
                    seen.push(text);
                }
            }
        }
        let has = |end: &str| seen.iter().any(|text| text.ends_with(end));
        if seen.iter().any(|text| text.contains("): requested")) && has("applied") {
            return;
        }
        assert!(Instant::now() < deadline, "{seen:?}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[when(regex = r"^node-(\d+) is back$")]
async fn when_back(w: &mut KisekiWorld, node: u64) {
    let cluster = w.cluster.cluster_guard.as_mut().expect("a cluster");
    let started = cluster.restart_node_beside_a_dead_one(node).await;
    started.expect("started");
}

#[then(regex = r"^within (\d+) seconds node-(\d+) is evicted$")]
async fn then_evicted(w: &mut KisekiWorld, secs: u64, node: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let one = cluster(w).node(1);
        let asked = one.http.get(one.admin_url("admin/drains")).send().await;
        let listed: Value = asked.expect("GET").json().await.expect("JSON");
        let drains = listed["drains"].as_array().expect("drains");
        let evicted = |d: &Value| d["node_id"] == node && d["state"] == "Evicted";
        if drains.iter().any(evicted) {
            return;
        }
        assert!(Instant::now() < deadline, "{listed}");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// `I-NG7`: what it did last is on its disk only.
#[then(
    regex = r"^within (\d+) seconds the audit log says from when on the records of node-(\d+) are missing$"
)]
async fn then_a_gap(w: &mut KisekiWorld, seconds: u64, node: u64) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        let gaps = super::identity::gaps_in_the_audit_log(w);
        match gaps {
            // The other one was killed too, and has a gap of its own.
            Ok(gaps) if gaps.iter().any(|(of, _)| *of == node) => return,
            told => assert!(Instant::now() < deadline, "{told:?}"),
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[then(
    regex = r"^within (\d+) seconds nodes 1, 2 and 3 alone vote in the control plane and the audit log$"
)]
async fn then_three_vote(w: &mut KisekiWorld, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    for node in [1, 2, 3] {
        loop {
            let one = cluster(w).node(node);
            let asked = one.http.get(one.admin_url("admin/test/control/leader"));
            let now: Value = asked.send().await.expect("GET").json().await.expect("JSON");
            let three = serde_json::json!([1, 2, 3]);
            if now["voters"] == three && now["audit_voters"] == three {
                break;
            }
            assert!(Instant::now() < deadline, "node-{node}: {now}");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

#[when(regex = r"^node-(\d+) is killed for good$")]
async fn when_killed(w: &mut KisekiWorld, node: u64) {
    let cluster = w.cluster.cluster_guard.as_mut().expect("a cluster");
    cluster.kill_node(node).await.expect("killed");
}

/// The control plane has to take the change, and the audit log the record of it.
#[then(
    regex = r"^within (\d+) seconds a cluster admin can change the cluster's settings, and it is on record$"
)]
async fn then_it_goes_on(w: &mut KisekiWorld, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    let admin = cluster(w).mtls_certs().expect("an mTLS cluster");
    let admin = admin.mint_admin_cert("dora");
    // Whoever leads the control plane takes it. Nodes 3 and 4 are gone.
    let mut asked = [1, 2].into_iter().cycle();
    while let Err(e) = admin_with(
        w,
        &admin,
        asked.next().expect("endless"),
        &["shards", "by-itself", "off"],
    ) {
        assert!(Instant::now() < deadline, "{e}");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let now = admin_with(w, &admin, 1, &["shards", "by-itself", "show"]).expect("shown");
    assert_eq!(now["on"], false, "{now}");
    loop {
        let events = audit_events_on_node(cluster(w).node(1)).await;
        let text = |e: &Value| e["description"].as_str().unwrap_or_default().to_owned();
        let of_her = |e: &Value| e.to_string().contains("dora") && text(e).contains("applied");
        if events.iter().any(of_her) {
            return;
        }
        assert!(Instant::now() < deadline, "{events:?}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}
