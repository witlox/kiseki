#![allow(clippy::expect_used)]
//! `I-L2`: a node comes back without its disk.

use std::time::{Duration, Instant};

use cucumber::{then, when};

use crate::KisekiWorld;

const BUCKET: &str = "lost-disk";
/// The node whose disk is lost. It leads some of the shards.
const LOST: u64 = 2;
/// What new leaders need, and more.
const PATIENCE: Duration = Duration::from_secs(60);

fn cluster(w: &mut KisekiWorld) -> &mut super::cluster_harness::ClusterHarness {
    w.cluster.cluster_guard.as_mut().expect("no cluster")
}

/// Every other one is too large to be kept inline.
fn content(i: usize) -> Vec<u8> {
    let times = if i.is_multiple_of(2) { 1 } else { 2000 };
    format!("object {i};").into_bytes().repeat(times)
}

pub(super) async fn until_ok(what: &str, send: impl Fn() -> reqwest::RequestBuilder) -> Vec<u8> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let answer = send().timeout(Duration::from_secs(20)).send().await;
        let said = match answer {
            Ok(r) if r.status().is_success() => return r.bytes().await.expect("body").to_vec(),
            Ok(r) => format!("{}: {}", r.status(), r.text().await.unwrap_or_default()),
            Err(e) => e.to_string(),
        };
        assert!(Instant::now() < deadline, "{what}: {said}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn put(w: &mut KisekiWorld, node: u64, objects: std::ops::Range<usize>) {
    let base = cluster(w).node(node).s3_base.clone();
    let http = reqwest::Client::new();
    for i in objects {
        let url = format!("{base}/{BUCKET}/o{i}");
        until_ok(&format!("PUT o{i}"), || http.put(&url).body(content(i))).await;
    }
}

#[when(regex = r"^a client writes (\d+) objects and node-2 comes back with an empty disk$")]
async fn when_disk_lost(w: &mut KisekiWorld, objects: usize) {
    put(w, 1, 0..objects).await;
    let kept = &mut w.cluster.name_index_state;
    kept.insert("lost_disk_objects".into(), objects.to_string());
    cluster(w)
        .replace_disk(LOST)
        .await
        .expect("replace the disk");
}

/// Node-2 knows no voters before a group has taken it in. Every read asks the first shard
/// and the control plane as well, whether there is such a namespace.
#[then(
    regex = r"^every shard that the namespace needs, and the control plane, has node-2 as a voter again within (\d+) seconds$"
)]
async fn then_votes_again(w: &mut KisekiWorld, secs: u64) {
    let ids = w.cluster.name_index_state["fwd_shard_ids"].clone();
    let port = cluster(w).node(LOST).ports.metrics;
    let http = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(secs);
    let first = super::multi_node_admin::bootstrap_shard_id_string();
    let shards = ids.split(',').chain([first.as_str()]);
    let groups = shards.map(|id| format!("cluster/shards/{id}/leader"));
    for group in groups.chain(["admin/test/control/leader".to_owned()]) {
        let url = format!("http://127.0.0.1:{port}/{group}");
        loop {
            let view: serde_json::Value = match http.get(&url).send().await {
                Ok(r) => r.json().await.unwrap_or_default(),
                Err(e) => serde_json::json!({ "error": e.to_string() }),
            };
            let voters = view["voters"].as_array().cloned().unwrap_or_default();
            if voters.contains(&LOST.into()) && voters.len() == 3 {
                break;
            }
            assert!(Instant::now() < deadline, "{group} on node-2: {view}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    // Node-2 is among them already while the change is half made, and until its other half
    // is made, which the leader does by itself, the group needs node-3 as well.
    tokio::time::sleep(Duration::from_secs(2)).await;
}

#[then(
    regex = r"^with node-3 stopped a client writes (\d+) more objects through node-1 and reads all of them on node-2$"
)]
async fn then_counts_again(w: &mut KisekiWorld, more: usize) {
    let before = &w.cluster.name_index_state["lost_disk_objects"];
    let before: usize = before.parse().expect("a number");
    cluster(w).kill_node(3).await.expect("stop node-3");
    put(w, 1, before..before + more).await;
    let base = cluster(w).node(LOST).s3_base.clone();
    let http = reqwest::Client::new();
    for i in 0..before + more {
        let url = format!("{base}/{BUCKET}/o{i}");
        let got = until_ok(&format!("GET o{i}"), || http.get(&url)).await;
        assert!(got == content(i), "o{i} is another one");
    }
    cluster(w).restart_node(3).await.expect("start node-3");
}
