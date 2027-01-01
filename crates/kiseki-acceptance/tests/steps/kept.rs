//! ADR-010 §2, `I-C2b`: what HIPAA applies to stays when its tenant ends it, with real servers and
//! `kiseki-admin`. The tenant and its two buckets are those of `compression`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use cucumber::{given, then, when};
use kiseki_common::ids::OrgId;

use super::clocks::set_ahead;
use super::cluster_harness::{acquire_own, ClusterHarness};
use super::compression::LEN;
use super::mtls_certs::MtlsCerts;
use super::multi_node::cluster;
use super::native_gateway::tenant_https;
use super::s3_keys::admin;
use crate::KisekiWorld;

const PATIENCE: Duration = Duration::from_secs(60);
const AGAIN: Duration = Duration::from_millis(250);
const DAY_S: u64 = 24 * 3600;
/// Longer than what is kept is kept.
const SEVEN_YEARS_S: u64 = 7 * 366 * DAY_S;
const BACK: &str = "found-again";

/// The status and the body of `method` on an object.
async fn ask(
    w: &KisekiWorld,
    method: reqwest::Method,
    node: u64,
    (bucket, name): (&str, &str),
) -> (u16, Vec<u8>) {
    let client = tenant_https(cluster(w), OrgId(w.compressing.tenant)).expect("a client");
    let port = cluster(w).node(node).ports.s3_http;
    let url = format!("https://localhost:{port}/{bucket}/{name}");
    let got = client.request(method, url).send().await.expect("an answer");
    let status = got.status().as_u16();
    (status, got.bytes().await.expect("a body").to_vec())
}

/// Asks until the status is `wanted`, as a node may be behind for some seconds (`I-CS2`).
async fn ask_until(
    w: &KisekiWorld,
    method: reqwest::Method,
    node: u64,
    of: (&str, &str),
    wanted: u16,
) -> Vec<u8> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let (status, body) = ask(w, method.clone(), node, of).await;
        if status == wanted {
            return body;
        }
        let why = String::from_utf8_lossy(&body[..body.len().min(300)]);
        assert!(
            Instant::now() < deadline,
            "{method} {of:?} at node-{node}: {status} {why}"
        );
        tokio::time::sleep(AGAIN).await;
    }
}

/// What no name leads to in `bucket`, as node `first` tells the tenant's admin.
fn without_a_name(w: &KisekiWorld, first: usize, bucket: &str) -> Vec<(String, u64)> {
    let tenant = w.compressing.tenant.to_string();
    let listed = admin(w, &tenant, first, &["unnamed", "list", bucket]).expect("unnamed list");
    let of = |object: &serde_json::Value| {
        let id = object["id"].as_str().expect("an id").to_owned();
        (id, object["size_bytes"].as_u64().expect("a size"))
    };
    listed.as_array().expect("a list").iter().map(of).collect()
}

#[when("it deletes all that it stored, each object through another node")]
async fn when_deleted(w: &mut KisekiWorld) {
    let stored = w.compressing.stored.clone();
    assert_eq!(stored.len(), 6, "three in each bucket");
    // Each was stored through 1, 2 and 3.
    for (node, (bucket, name)) in [2, 3, 1].into_iter().cycle().zip(&stored) {
        ask_until(w, reqwest::Method::DELETE, node, (bucket, name), 204).await;
    }
}

#[then("no node has any of them for a client")]
async fn then_gone(w: &mut KisekiWorld) {
    for (bucket, name) in w.compressing.stored.clone() {
        for node in 1..=3 {
            ask_until(w, reqwest::Method::GET, node, (&bucket, &name), 404).await;
        }
    }
}

#[then(
    "its admin sees those of the bucket with the tag at every node, and they count for its quota"
)]
async fn then_kept(w: &mut KisekiWorld) {
    let made = w.compressing.clone();
    let tenant = made.tenant.to_string();
    let first = without_a_name(w, 0, &made.hipaa);
    assert_eq!(first.iter().map(|o| o.1).collect::<Vec<_>>(), [LEN; 3]);
    for node in 0..3 {
        assert_eq!(without_a_name(w, node, &made.hipaa), first);
        assert_eq!(without_a_name(w, node, &made.plain), []);
    }
    for (bucket, all) in [(&made.hipaa, 3 * LEN), (&made.plain, 0)] {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let shown = admin(w, &tenant, 0, &["quota", "show", bucket]).expect("quota show");
            let of = &shown["namespaces"][0];
            let held = of["held"].as_bool().expect("held or not");
            let replaced = if held { &of["replaced"] } else { &of["used"] };
            if replaced == all && of["used"] == 0 {
                break;
            }
            assert!(Instant::now() < deadline, "{bucket}: {shown}");
            tokio::time::sleep(AGAIN).await;
        }
    }
}

#[then("its admin cannot remove them, and can give one a name again, which every node serves")]
async fn then_not_removed(w: &mut KisekiWorld) {
    let made = w.compressing.clone();
    let tenant = made.tenant.to_string();
    let kept = without_a_name(w, 0, &made.hipaa);
    for (id, _) in &kept {
        let told = admin(w, &tenant, 1, &["unnamed", "remove", &made.hipaa, id]);
        let why = told.expect_err("removed");
        assert!(why.contains("HIPAA applies"), "{why}");
    }
    let name = ["unnamed", "name", &made.hipaa, &kept[0].0, BACK];
    let named = admin(w, &tenant, 2, &name).expect("unnamed name");
    assert_eq!(named["old_removed"], false, "{named}");
    for node in 1..=3 {
        let got = ask_until(w, reqwest::Method::GET, node, (&made.hipaa, BACK), 200).await;
        assert_eq!(got.len() as u64, LEN);
        // What `compression` stores says the name that it was stored under, again and again.
        let its = |(bucket, name): &(String, String)| {
            *bucket == made.hipaa && got.starts_with(name.as_bytes())
        };
        assert!(made.stored.iter().any(its), "from node-{node}");
    }
    assert_eq!(without_a_name(w, 0, &made.hipaa), kept, "all still there");
}

#[given("a 3-node mTLS kiseki cluster that looks each second for what can leave")]
async fn given_cluster(w: &mut KisekiWorld) {
    let env = [("KISEKI_CHUNK_RECLAIM_GRACE_S", "2")];
    let env = env.map(|(name, value)| (name.to_owned(), value.to_owned()));
    let certs = Arc::new(MtlsCerts::generate(&[1, 2, 3]));
    let start = || ClusterHarness::start_mtls_with(3, certs, env.to_vec());
    let arc = acquire_own("kept for years", start)
        .await
        .expect("a cluster");
    w.cluster.cluster_guard = Some(arc.lock_owned().await);
}

/// Whichever of them leads the bucket's shard, it has such a clock once. What the others agreed
/// on before still counts then, so only a node that asks its own clock alone ends something.
#[then("nothing that is kept leaves while one node after the other says it is seven years later")]
async fn then_one_clock_ends_nothing(w: &mut KisekiWorld) {
    let hipaa = w.compressing.hipaa.clone();
    let kept = without_a_name(w, 0, &hipaa);
    assert_eq!(kept.len(), 3);
    for node in 1..=3 {
        set_ahead(w, node, SEVEN_YEARS_S).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        set_ahead(w, node, 0).await;
        assert_eq!(without_a_name(w, 0, &hipaa), kept, "node-{node}");
    }
}

/// Node 3 is right, and the other two agree with each other.
#[then("an object is over since the time that two of three clocks say")]
async fn then_the_time_of_most(w: &mut KisekiWorld) {
    const HOUR_S: u64 = 3600;
    let made = w.compressing.clone();
    let before = without_a_name(w, 0, &made.hipaa);
    for node in [1, 2] {
        set_ahead(w, node, HOUR_S).await;
    }
    // Each node looks every ten seconds.
    tokio::time::sleep(Duration::from_secs(12)).await;
    super::compression::stored(w, 3, &made.hipaa).await;
    let (_, name) = w.compressing.stored.last().expect("stored").clone();
    let from = now_s();
    ask_until(w, reqwest::Method::DELETE, 3, (&made.hipaa, &name), 204).await;
    let until = now_s();
    let after = without_a_name(w, 2, &made.hipaa);
    let new = after.iter().find(|o| !before.contains(o));
    let (id, _) = new.expect("it is kept");
    let tenant = made.tenant.to_string();
    let told = admin(w, &tenant, 2, &["unnamed", "remove", &made.hipaa, id]);
    let why = told.expect_err("removed");
    let (_, said) = why.split_once("until ").expect("a time");
    let said: u64 = said.split(' ').next().unwrap().parse().expect("seconds");
    let since = said - 2192 * DAY_S;
    assert!(
        (from + HOUR_S - 5..=until + HOUR_S + 5).contains(&since),
        "{since}, and it was deleted between {from} and {until}, when two clocks were an hour ahead"
    );
}

#[then("all that is kept leaves once every clock says that it is seven years later")]
async fn then_all_leave(w: &mut KisekiWorld) {
    let hipaa = w.compressing.hipaa.clone();
    for node in 1..=3 {
        set_ahead(w, node, SEVEN_YEARS_S).await;
    }
    let deadline = Instant::now() + PATIENCE;
    for node in 0..3 {
        loop {
            let left = without_a_name(w, node, &hipaa);
            if left.is_empty() {
                break;
            }
            assert!(Instant::now() < deadline, "{left:?}");
            tokio::time::sleep(AGAIN).await;
        }
    }
}

fn now_s() -> u64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.expect("after 1970").as_secs()
}
