#![allow(clippy::unwrap_used, clippy::expect_used)]
//! #365: what is stored under a system key that a cluster admin retires is
//! sealed again under a later one, on servers that go on serving
//! (ADR-003 Rev 3).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cucumber::{given, then, when};
use kiseki_common::ids::OrgId;

use super::cluster_harness::{acquire_own, ClusterHarness, NodeHandle};
use super::mtls_certs::MtlsCerts;
use super::multi_node::{composition_chunks_any_node, inspect_chunk, scrape_metrics};
use super::multi_node_admin::audit_events_on_node;
use super::native_gateway::tenant_https;
use super::s3_keys::{admin_beside, rights_file, OPEN};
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

fn env() -> Vec<(String, String)> {
    let env = [
        ("KISEKI_MASTER_KEY_POLL_SECS", "1"),
        ("KISEKI_CHUNK_RECLAIM_GRACE_S", "2"),
        // Else the harness has no log let go of anything.
        ("KISEKI_WATERMARK_ADVANCE_INTERVAL_MS", "500"),
    ];
    env.map(|(name, value)| (name.to_owned(), value.to_owned()))
        .to_vec()
}

#[given(regex = r"^a (\d)-node kiseki cluster that hears of new keys every second$")]
async fn given_cluster(w: &mut KisekiWorld, nodes: u64) {
    let start = || ClusterHarness::start_with_env(nodes, env());
    let arc = acquire_own("retired keys", start).await.expect("a cluster");
    w.cluster.cluster_guard = Some(arc.lock_owned().await);
}

/// With TLS, and a keyserver that is told where the nodes are.
#[given("a 3-node mTLS kiseki cluster whose keyserver asks the nodes before it destroys keys")]
async fn given_asking_cluster(w: &mut KisekiWorld) {
    let certs = Arc::new(MtlsCerts::generate(&[1, 2, 3]));
    let of_the_cluster = Arc::clone(&certs);
    let start = || ClusterHarness::start_mtls_with(3, of_the_cluster, env());
    let started = acquire_own("destroyed keys", start).await;
    let guard = started.expect("a cluster").lock_owned().await;
    let addrs = guard.nodes().map(|n| n.ports.grpc_data);
    let addrs: Vec<_> = addrs.map(|port| format!("127.0.0.1:{port}")).collect();
    guard.keyserver().ask_nodes(&addrs).await.expect("restart");
    w.cluster.cluster_guard = Some(guard);
    // With certificates somebody is asking, and rights decide.
    let open = rights_file(&format!("{OPEN}\n"));
    let set = ["rights", "set", "default", open.path().to_str().unwrap()];
    let admin = certs.mint_tenant_admin_cert(&OrgId::BOOTSTRAP.0.to_string());
    let deadline = Instant::now() + Duration::from_secs(60);
    while let Err(why) = admin_beside(w, &admin, 0, &set).await {
        assert!(Instant::now() < deadline, "{why}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Who stores and reads the objects, and where a node has them.
fn objects_at(w: &KisekiWorld, node: &NodeHandle) -> (reqwest::Client, String) {
    if cluster(w).mtls_certs().is_none() {
        return (node.http.clone(), format!("{}/default", node.s3_base));
    }
    let client = tenant_https(cluster(w), OrgId::BOOTSTRAP).expect("a client");
    let port = node.ports.s3_http;
    (client, format!("https://localhost:{port}/default"))
}

/// Returns the object's id.
async fn put(w: &KisekiWorld, name: &str, content: Vec<u8>, deadline: Instant) -> String {
    loop {
        let guard = cluster(w);
        let node = guard.node(guard.leader_id().await.unwrap_or(1));
        let (http, at) = objects_at(w, node);
        let put = http.put(format!("{at}/{name}"));
        let put = put.body(content.clone()).send().await;
        if let Some(put) = put.ok().filter(|r| r.status().is_success()) {
            let id = put.headers()["etag"].to_str().unwrap();
            return id.trim_matches('"').to_owned();
        }
        assert!(Instant::now() < deadline, "PUT {name}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// In their chunks, each on so many nodes.
#[given(regex = r"^three large objects, of which (\d) nodes have a part each$")]
async fn given_objects(w: &mut KisekiWorld, holders: usize) {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut all = Vec::new();
    for name in OBJECTS {
        let id = put(w, name, content(name), deadline).await;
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
    let id = said["retirement"].as_str().unwrap().to_owned();
    let state = &mut w.cluster.name_index_state;
    state.insert("retirement".into(), id);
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
    let objects = OBJECTS.map(|name| (name, content(name)));
    read_everywhere(w, &objects).await;
}

async fn read_everywhere(w: &KisekiWorld, objects: &[(&str, Vec<u8>)]) {
    let deadline = Instant::now() + Duration::from_secs(30);
    for node in cluster(w).nodes() {
        let (http, at) = objects_at(w, node);
        for (name, content) in objects {
            loop {
                let got = http.get(format!("{at}/{name}")).send().await;
                if let Some(got) = got.ok().filter(|r| r.status().is_success()) {
                    let got = got.bytes().await.expect("a body");
                    assert!(got == *content, "node-{}: {name}", node.node_id);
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

/// Less than what is kept inline.
fn small_content(name: &str) -> Vec<u8> {
    format!("{name} is small").into_bytes()
}

const SMALL: [&str; 3] = ["retired-small-0", "retired-small-1", "retired-small-2"];

/// The epoch that the node's own bytes of the small object are under.
async fn small_epoch(node: &NodeHandle, chunk: &str) -> Option<u64> {
    let said = inspect_chunk(node, chunk).await;
    said.get("small_object_epoch").expect("said").as_u64()
}

#[given("three small objects, which every node has")]
async fn given_small(w: &mut KisekiWorld) {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut all = Vec::new();
    for name in SMALL {
        let id = put(w, name, small_content(name), deadline).await;
        all.extend(composition_chunks_any_node(cluster(w), &id).await);
    }
    assert_eq!(all.len(), SMALL.len());
    for chunk in &all {
        for node in cluster(w).nodes() {
            while small_epoch(node, chunk).await != Some(1) {
                assert!(Instant::now() < deadline, "node-{}", node.node_id);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    let state = &mut w.cluster.name_index_state;
    state.insert("retired-chunks".into(), all.join(" "));
}

/// What a node says of itself, by one of its metrics.
async fn metric(node: &NodeHandle, name: &str) -> f64 {
    let text = scrape_metrics(node).await;
    let line = text.lines().find(|l| l.split(' ').next() == Some(name));
    let line = line.unwrap_or_else(|| panic!("no {name}"));
    line.rsplit(' ').next().unwrap().parse().unwrap()
}

#[then(
    regex = r"^within (\d+) seconds every node has them under the new key, and no log has anything under the old one$"
)]
async fn then_small_new(w: &mut KisekiWorld, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    for node in cluster(w).nodes() {
        loop {
            let mut of = Vec::new();
            for chunk in chunks(w) {
                of.push(small_epoch(node, &chunk).await);
            }
            let logs = metric(node, "kiseki_logs_with_retiring_keys").await;
            let small = metric(node, "kiseki_small_objects_under_retiring_keys").await;
            if of == [Some(2); 3] && logs == 0.0 && small == 0.0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "node-{}: {of:?}, {logs} logs, {small} small objects",
                node.node_id
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

#[when("every node starts again, one after the other")]
async fn when_all_restart(w: &mut KisekiWorld) {
    let nodes: Vec<u64> = cluster(w).nodes().map(|n| n.node_id).collect();
    for node in nodes {
        let guard = w.cluster.cluster_guard.as_mut().expect("a cluster");
        guard.stop_node(node).await.expect("stop");
        guard.restart_node(node).await.expect("restart");
    }
}

/// From the first answer on: nothing may come back and be sealed again after that.
#[then(regex = r"^for (\d+) seconds every node has them under the new key$")]
async fn then_small_stay(w: &mut KisekiWorld, secs: u64) {
    let until = Instant::now() + Duration::from_secs(secs);
    let mut again = 0.0;
    while Instant::now() < until {
        for node in cluster(w).nodes() {
            for chunk in chunks(w) {
                assert_eq!(
                    small_epoch(node, &chunk).await,
                    Some(2),
                    "node-{}",
                    node.node_id
                );
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    for node in cluster(w).nodes() {
        again += metric(node, "kiseki_small_objects_sealed_again_total").await;
    }
    assert_eq!(again, 0.0, "a log had put old ones back");
}

#[then("every node reads the three small objects")]
async fn then_read_small(w: &mut KisekiWorld) {
    let objects = SMALL.map(|name| (name, small_content(name)));
    read_everywhere(w, &objects).await;
}

/// What a node answers to `kiseki-admin keys status` about the old keys.
async fn retirement(node: &NodeHandle) -> serde_json::Value {
    let asked = node.http.get(node.admin_url("admin/keys/status")).send();
    let said: serde_json::Value = asked.await.unwrap().json().await.expect("JSON");
    said["retirement"].clone()
}

/// The stopped node may have anything, and the others cannot be through without it.
#[then(regex = r"^for (\d+) seconds no node says that nobody needs the old key$")]
async fn then_not_through(w: &mut KisekiWorld, secs: u64) {
    let stopped: u64 = known(w, "retired-stopped").parse().unwrap();
    let until = Instant::now() + Duration::from_secs(secs);
    let mut asked = 0;
    while Instant::now() < until {
        for node in cluster(w).nodes().filter(|n| n.node_id != stopped) {
            let said = retirement(node).await;
            // The node has not heard of it yet.
            if said.is_null() {
                continue;
            }
            asked += 1;
            assert_eq!(said["through"], false, "{said}");
            assert_eq!(said["quiet_since_ms"], 0, "{said}");
            let of = said["nodes"].as_array().map(Vec::len);
            assert_eq!(of, Some(cluster(w).nodes().count()), "{said}");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(asked > 6, "{asked} answers");
}

#[then(
    regex = r"^within (\d+) seconds every node says that no node has anything under the old key, and since when$"
)]
async fn then_through(w: &mut KisekiWorld, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    for node in cluster(w).nodes() {
        loop {
            let said = retirement(node).await;
            let nodes = said["nodes"].as_array().cloned().unwrap_or_default();
            let none_left = nodes.iter().all(|n| n["state"] == "nothing left");
            let since = said["quiet_since_ms"].as_u64().unwrap_or(0);
            if said["through"] == true
                && since > 0
                && none_left
                && nodes.len() == cluster(w).nodes().count()
            {
                break;
            }
            assert!(Instant::now() < deadline, "node-{}: {said}", node.node_id);
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

#[when("that node starts once more")]
async fn when_once_more(w: &mut KisekiWorld) {
    let since = retirement(cluster(w).nodes().next().unwrap()).await;
    let since = since["quiet_since_ms"].as_u64().unwrap();
    let state = &mut w.cluster.name_index_state;
    state.insert("retired-since".into(), since.to_string());
    let node = known(w, "retired-stopped").parse().unwrap();
    let guard = w.cluster.cluster_guard.as_mut().unwrap();
    guard.stop_node(node).await.unwrap();
    guard.restart_node(node).await.unwrap();
}

/// A node that starts does not know for half a minute what its logs have. That is no find.
#[then(
    regex = r"^for (\d+) seconds no node says that anybody has something, and it is so since the same time$"
)]
async fn then_still_quiet(w: &mut KisekiWorld, secs: u64) {
    let since: u64 = known(w, "retired-since").parse().unwrap();
    let until = Instant::now() + Duration::from_secs(secs);
    let mut asked = 0;
    while Instant::now() < until {
        for node in cluster(w).nodes() {
            let said = retirement(node).await;
            if said.is_null() {
                continue;
            }
            asked += 1;
            assert_eq!(said["quiet_since_ms"], since, "{said}");
            for of in said["nodes"].as_array().into_iter().flatten() {
                assert_ne!(of["state"], "has some", "{said}");
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(asked > 100, "{asked} answers");
}

/// As an admin asks for it. The command waits for the keyserver, which asks the nodes.
async fn destroy(w: &KisekiWorld) -> Result<serde_json::Value, String> {
    let guard = cluster(w);
    let id = known(w, "retirement");
    tokio::task::block_in_place(|| guard.keyserver().destroy_system_keys(&id))
}

#[then(regex = r#"^the old key cannot be destroyed, because "(.*)"$"#)]
async fn then_refused(w: &mut KisekiWorld, why: String) {
    let refused = destroy(w).await.expect_err("it is still needed");
    assert!(refused.contains(&why), "{refused}");
    let given = cluster(w).keyserver().gives_out(1).await.unwrap();
    assert_eq!(given, Ok(()), "the key is still there");
}

#[when("one of the nodes, not the leader, stops")]
async fn when_one_stops(w: &mut KisekiWorld) {
    given_one_stopped(w).await;
}

/// The node that was away has to count first.
#[when(regex = r"^a cluster admin destroys the old key, which succeeds within (\d+) seconds$")]
async fn when_destroyed(w: &mut KisekiWorld, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        match destroy(w).await {
            Ok(said) => return assert_eq!(said["destroyed_up_to"], 1, "{said}"),
            Err(e) => assert!(Instant::now() < deadline, "{e}"),
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[then("the keyserver has the old key no more, also after it has started again")]
async fn then_gone(w: &mut KisekiWorld) {
    let keyserver = cluster(w).keyserver();
    for starts in 0..2 {
        if starts > 0 {
            keyserver.stop_process();
            keyserver.start_process().await.unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        // It does not lead at once after a start.
        while keyserver.gives_out(2).await.unwrap().is_err() {
            assert!(Instant::now() < deadline, "it has no key at all");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let old = keyserver.gives_out(1).await.unwrap();
        let why = old.expect_err("the old key is destroyed");
        assert!(why.contains("epoch"), "{why}");
    }
}

#[then("the audit log says who destroyed it and why")]
async fn then_on_record(w: &mut KisekiWorld) {
    let id = known(w, "retirement");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let events = audit_events_on_node(cluster(w).nodes().next().unwrap()).await;
        let about: Vec<_> = events
            .iter()
            .filter(|e| e.to_string().contains(&id) && e.to_string().contains("destroy"))
            .collect();
        let has = |what: &str| about.iter().any(|e| e.to_string().contains(what));
        if has("old") && has("ops") && has("applied, up to epoch 1") {
            return;
        }
        assert!(Instant::now() < deadline, "{about:?} of {}", events.len());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[then("every node starts without the old key, and reads the three objects")]
async fn then_read_after(w: &mut KisekiWorld) {
    when_all_restart(w).await;
    let objects = OBJECTS.map(|name| (name, content(name)));
    read_everywhere(w, &objects).await;
}
