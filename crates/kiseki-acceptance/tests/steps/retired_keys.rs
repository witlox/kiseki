#![allow(clippy::unwrap_used, clippy::expect_used)]
//! #365: what is stored under a system key that a cluster admin retires is
//! sealed again under a later one, on servers that go on serving
//! (ADR-003 Rev 3).

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use cucumber::{given, then, when};

use super::cluster_harness::{acquire_own, ClusterHarness, NodeHandle};
use super::multi_node::{composition_chunks_any_node, inspect_chunk, scrape_metrics};
use crate::KisekiWorld;

const OBJECTS: [&str; 3] = ["retired-0", "retired-1", "retired-2"];

/// More than what is kept inline, and like no other.
fn content(name: &str) -> Vec<u8> {
    format!("{name};").into_bytes().repeat(20_000)
}

fn cluster(w: &KisekiWorld) -> &ClusterHarness {
    w.cluster.cluster_guard.as_ref().expect("a cluster")
}

fn known(w: &KisekiWorld, what: &str) -> String {
    w.cluster.name_index_state[what].clone()
}

fn chunks(w: &KisekiWorld) -> Vec<String> {
    let chunks = known(w, "retired-chunks");
    chunks.split(' ').map(str::to_owned).collect()
}

/// Under which epochs the node has parts of the chunk.
async fn epochs(node: &NodeHandle, chunk: &str) -> BTreeSet<u64> {
    let said = inspect_chunk(node, chunk).await;
    let of = said["epochs"].as_array();
    let of = of.unwrap_or_else(|| panic!("node-{}: {said}", node.node_id));
    of.iter().map(|epoch| epoch.as_u64().unwrap()).collect()
}

/// How many nodes have parts of the chunk under these epochs, and no others.
async fn nodes_with(w: &KisekiWorld, chunk: &str, want: &[u64]) -> usize {
    let mut with = 0;
    for node in cluster(w).nodes() {
        let has = epochs(node, chunk).await;
        with += usize::from(has.iter().eq(want));
    }
    with
}

#[given(regex = r"^a (\d)-node kiseki cluster that hears of new keys every second$")]
async fn given_cluster(w: &mut KisekiWorld, nodes: u64) {
    let env = [
        ("KISEKI_MASTER_KEY_POLL_SECS", "1"),
        ("KISEKI_CHUNK_RECLAIM_GRACE_S", "2"),
    ];
    let env = env.map(|(name, value)| (name.to_owned(), value.to_owned()));
    let start = || ClusterHarness::start_with_env(nodes, env.to_vec());
    let arc = acquire_own("retired keys", start).await.expect("a cluster");
    w.cluster.cluster_guard = Some(arc.lock_owned().await);
}

/// In their chunks, each on so many nodes.
#[given(regex = r"^three large objects, of which (\d) nodes have a part each$")]
async fn given_objects(w: &mut KisekiWorld, holders: usize) {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut all = Vec::new();
    for name in OBJECTS {
        let id = loop {
            let guard = cluster(w);
            let node = guard.node(guard.leader_id().await.unwrap_or(1));
            let url = format!("{}/default/{name}", node.s3_base);
            let put = node.http.put(&url).body(content(name)).send().await;
            if let Some(put) = put.ok().filter(|r| r.status().is_success()) {
                let id = put.headers()["etag"].to_str().unwrap();
                break id.trim_matches('"').to_owned();
            }
            assert!(Instant::now() < deadline, "PUT {name}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        let of = composition_chunks_any_node(cluster(w), &id).await;
        assert!(!of.is_empty(), "{name} has no chunks");
        all.extend(of);
    }
    for chunk in &all {
        while nodes_with(w, chunk, &[1]).await != holders {
            assert!(
                Instant::now() < deadline,
                "{chunk} is not on {holders} nodes"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let state = &mut w.cluster.name_index_state;
    state.insert("retired-chunks".into(), all.join(" "));
    state.insert("retired-holders".into(), holders.to_string());
}

#[given("one of the nodes, not the leader, is stopped")]
async fn given_one_stopped(w: &mut KisekiWorld) {
    let guard = w.cluster.cluster_guard.as_mut().expect("a cluster");
    let leader = guard.leader_id().await;
    let node = guard.nodes().map(|n| n.node_id);
    let node = node.filter(|id| Some(*id) != leader).max().unwrap();
    guard.stop_node(node).await.expect("stop");
    let state = &mut w.cluster.name_index_state;
    state.insert("retired-stopped".into(), node.to_string());
}

/// It is no holder that anybody would ask for its part.
#[given("the node that has no part of the first object is stopped")]
async fn given_other_stopped(w: &mut KisekiWorld) {
    let of = chunks(w);
    let mut without = Vec::new();
    for node in cluster(w).nodes() {
        if epochs(node, &of[0]).await.is_empty() {
            without.push(node.node_id);
        }
    }
    let [node] = without[..] else {
        panic!("{} is not on these: {without:?}", of[0]);
    };
    let guard = w.cluster.cluster_guard.as_mut().expect("a cluster");
    guard.stop_node(node).await.expect("stop");
    let state = &mut w.cluster.name_index_state;
    state.insert("retired-stopped".into(), node.to_string());
}

#[when("a cluster admin rotates the system key and retires the old one")]
async fn when_retired(w: &mut KisekiWorld) {
    let keyserver = cluster(w).keyserver();
    let new = keyserver.rotate_system_key().await.expect("rotate");
    assert_eq!(new, 2);
    let said = keyserver.retire_system_keys(new - 1).expect("retire");
    assert_eq!(said["up_to"], new - 1, "{said}");
}

/// The nodes that run have the new key, and the stopped one could not read
/// what is sealed under it.
#[then(regex = r"^for (\d+) seconds nothing is sealed again$")]
async fn then_nothing_yet(w: &mut KisekiWorld, secs: u64) {
    let stopped: u64 = known(w, "retired-stopped").parse().unwrap();
    let until = Instant::now() + Duration::from_secs(secs);
    let mut asked = 0;
    while Instant::now() < until {
        for node in cluster(w).nodes().filter(|n| n.node_id != stopped) {
            for chunk in chunks(w) {
                let has = epochs(node, &chunk).await;
                assert!(
                    has.iter().all(|e| *e == 1),
                    "node-{}: {has:?}",
                    node.node_id
                );
            }
        }
        asked += 1;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(asked > 3);
    let mut current = 0;
    for node in cluster(w).nodes().filter(|n| n.node_id != stopped) {
        let text = scrape_metrics(node).await;
        current += usize::from(text.contains("\nkiseki_master_key_epoch 2\n"));
    }
    assert_eq!(
        current,
        cluster(w).nodes().count() - 1,
        "all that run have the new key"
    );
}

#[when("the stopped node comes back")]
async fn when_back(w: &mut KisekiWorld) {
    let stopped = known(w, "retired-stopped").parse().unwrap();
    let guard = w.cluster.cluster_guard.as_mut().expect("a cluster");
    guard.restart_node(stopped).await.expect("restart");
}

#[then(
    regex = r"^within (\d+) seconds all their parts are under the new key, and none is left under the old one$"
)]
async fn then_all_new(w: &mut KisekiWorld, secs: u64) {
    let holders: usize = known(w, "retired-holders").parse().unwrap();
    let deadline = Instant::now() + Duration::from_secs(secs);
    for chunk in chunks(w) {
        loop {
            let (new, none) = (
                nodes_with(w, &chunk, &[2]).await,
                nodes_with(w, &chunk, &[]).await,
            );
            if new == holders && new + none == cluster(w).nodes().count() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{chunk}: {new} have the new one only, {none} nothing"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

#[then("every node reads the three objects")]
async fn then_read(w: &mut KisekiWorld) {
    let deadline = Instant::now() + Duration::from_secs(30);
    for node in cluster(w).nodes() {
        for name in OBJECTS {
            let url = format!("{}/default/{name}", node.s3_base);
            loop {
                let got = node.http.get(&url).send().await;
                if let Some(got) = got.ok().filter(|r| r.status().is_success()) {
                    let got = got.bytes().await.expect("a body");
                    assert!(got == content(name), "node-{}: {name}", node.node_id);
                    break;
                }
                assert!(Instant::now() < deadline, "node-{}: {name}", node.node_id);
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

/// The leader of the shard counted them, once each.
#[then("the servers say that nothing is left under the old key")]
async fn then_said(w: &mut KisekiWorld) {
    let of = |text: &str, name: &str| -> f64 {
        let line = text.lines().find(|l| l.split(' ').next() == Some(name));
        let line = line.unwrap_or_else(|| panic!("no {name}"));
        line.rsplit(' ').next().unwrap().parse().unwrap()
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (mut again, mut left) = (0.0, 0.0);
        for node in cluster(w).nodes() {
            let text = scrape_metrics(node).await;
            again += of(&text, "kiseki_chunks_sealed_again_total");
            left += of(&text, "kiseki_chunks_under_retiring_keys");
        }
        if left == 0.0 && again >= chunks(w).len() as f64 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{again} sealed again, {left} left"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
