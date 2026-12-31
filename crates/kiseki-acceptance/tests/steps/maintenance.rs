//! I-O6, ADR-025 (2026-12-31): real servers whose cluster, or one shard of it, is in maintenance.

use std::time::{Duration, Instant};

use cucumber::{given, then, when};
use kiseki_common::ids::OrgId;
use kiseki_proto::v1 as pb;

use super::cluster_harness::{acquire_own, ClusterHarness};
use super::multi_node::{cluster, post_to_control_leader};
use super::multi_node_admin::mtls_storage_admin;
use super::native_gateway::tenant_https;
use super::s3_keys::{admin, admin_with, anyone_makes_buckets, rights_file, OPEN};
use crate::KisekiWorld;

const PATIENCE: Duration = Duration::from_secs(60);
const NODES: [u64; 3] = [1, 2, 3];
/// More than what is kept inline.
const LEN: usize = 100_000;

/// A tenant and two buckets with an object of each node.
#[derive(Clone, Debug, Default)]
pub struct Maintained {
    tenant: uuid::Uuid,
    buckets: Vec<String>,
}

fn client(w: &KisekiWorld) -> reqwest::Client {
    tenant_https(cluster(w), OrgId(w.maintained.tenant)).expect("a client")
}

fn url(w: &KisekiWorld, node: u64, path: &str) -> String {
    let port = cluster(w).node(node).ports.s3_http;
    format!("https://localhost:{port}/{path}")
}

fn content(name: &str) -> Vec<u8> {
    name.bytes().cycle().take(LEN).collect()
}

async fn status(ask: reqwest::RequestBuilder) -> u16 {
    ask.send().await.expect("an answer").status().as_u16()
}

/// Asks again until the answer is a success, for a node that is a moment behind.
async fn succeeds(what: &str, ask: reqwest::RequestBuilder) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let got = status(ask.try_clone().unwrap()).await;
        if (200..300).contains(&got) {
            return;
        }
        let again = matches!(got, 403 | 404 | 503) && Instant::now() < deadline;
        assert!(again, "{what}: {got}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// `kiseki-admin maintenance …`, as a cluster admin.
fn maintenance(w: &KisekiWorld, args: &[&str]) -> serde_json::Value {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let args = [&["maintenance"], args].concat();
    admin_with(w, &certs.mint_admin_cert("ops-stop"), 1, &args).expect("kiseki-admin maintenance")
}

/// Node `node` takes nothing new for `bucket`, and says that one can try again. What it refuses it
/// has not done.
async fn refuses(w: &KisekiWorld, node: u64, bucket: &str) {
    let http = client(w);
    let new = url(w, node, &format!("{bucket}/new-{node}"));
    for body in [content("new"), b"small".to_vec()] {
        assert_eq!(
            status(http.put(&new).body(body)).await,
            503,
            "PUT at node-{node}"
        );
    }
    for of in NODES {
        let there = url(w, node, &format!("{bucket}/from-{of}"));
        assert_eq!(
            status(http.delete(&there)).await,
            503,
            "DELETE at node-{node}"
        );
    }
    assert_eq!(status(http.get(&new)).await, 404, "GET at node-{node}");
}

async fn serves(w: &KisekiWorld, node: u64, bucket: &str) {
    for of in NODES {
        let name = format!("from-{of}");
        let get = client(w).get(url(w, node, &format!("{bucket}/{name}")));
        let got = get.send().await.expect("an answer");
        assert_eq!(got.status().as_u16(), 200, "GET of {name} at node-{node}");
        let body = got.bytes().await.expect("a body");
        assert!(body == content(&name), "{name} at node-{node}");
    }
}

#[given("a 3-node mTLS kiseki cluster of its own, and two buckets with objects")]
async fn given_buckets(w: &mut KisekiWorld) {
    let start = || ClusterHarness::start_mtls(3);
    let arc = acquire_own("maintenance", start).await;
    w.cluster.cluster_guard = Some(arc.expect("a cluster").lock_owned().await);
    let tenant = uuid::Uuid::new_v4();
    w.maintained.tenant = tenant;
    for _ in 0..2 {
        let bucket = format!("kept-{}", uuid::Uuid::new_v4().simple());
        let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, bucket.as_bytes());
        let create = serde_json::json!({
            "namespace_id": id.to_string(),
            "tenant_id": tenant.to_string(),
            "shards": 1,
        });
        post_to_control_leader(w, "admin/topology/namespaces", &create).await;
        let open = rights_file(&format!("{OPEN}\n"));
        let path = open.path().to_str().expect("a path");
        admin(w, &tenant.to_string(), 0, &["rights", "set", &bucket, path]).expect("rights set");
        for node in NODES {
            let name = format!("from-{node}");
            let put = client(w).put(url(w, node, &format!("{bucket}/{name}")));
            succeeds("PUT", put.body(content(&name))).await;
        }
        w.maintained.buckets.push(bucket);
    }
    anyone_makes_buckets(w, &tenant.to_string(), OPEN);
}

#[when("a cluster admin puts the cluster into maintenance with kiseki-admin")]
async fn when_on(w: &mut KisekiWorld) {
    assert_eq!(maintenance(w, &["show"])["cluster"], false);
    let now = maintenance(w, &["on"]);
    // Every node goes by it and has stored what it took, or the command had waited for a minute.
    assert_eq!(
        (&now["cluster"], &now["done"]),
        (&true.into(), &true.into()),
        "{now}"
    );
    assert_eq!(now["nodes"].as_array().map(Vec::len), Some(3), "{now}");
}

#[then(
    "every node refuses new objects, deletes and new buckets for now, and serves what is stored"
)]
async fn then_refused(w: &mut KisekiWorld) {
    for node in NODES {
        for bucket in w.maintained.buckets.clone() {
            refuses(w, node, &bucket).await;
            serves(w, node, &bucket).await;
        }
        let bucket = url(w, node, &format!("made-{}", uuid::Uuid::new_v4().simple()));
        assert_eq!(
            status(client(w).put(bucket)).await,
            503,
            "a new bucket at node-{node}"
        );
    }
}

/// The only shard of the bucket.
async fn shard_of(w: &KisekiWorld, bucket: &str) -> String {
    let node = cluster(w).node(1);
    let told = node
        .http
        .get(node.admin_url("admin/topology/shards"))
        .send();
    let told: serde_json::Value = told.await.expect("an answer").json().await.expect("JSON");
    let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, bucket.as_bytes()).to_string();
    let mut all = told["shards"].as_array().expect("shards").iter();
    let of = all
        .find(|s| s["namespace_id"] == id.as_str())
        .expect("a shard");
    of["shard_id"].as_str().expect("an id").to_owned()
}

#[then("no shard is split, also not for an admin")]
async fn then_no_split(w: &mut KisekiWorld) {
    let ask = pb::SplitShardRequest {
        shard_id: shard_of(w, &w.maintained.buckets[0]).await,
        pivot_key: String::new(),
    };
    let mut there = mtls_storage_admin(cluster(w), 2).await;
    let refused = there.split_shard(ask).await.expect_err("in maintenance");
    assert_eq!(refused.code(), tonic::Code::FailedPrecondition, "{refused}");
    assert!(refused.message().contains("in maintenance"), "{refused}");
}

#[when("a node is started again meanwhile")]
async fn when_restarted(w: &mut KisekiWorld) {
    let guard = w.cluster.cluster_guard.as_mut().expect("a cluster");
    guard.kill_node(3).await.expect("killed");
    guard
        .restart_node_beside_a_dead_one(3)
        .await
        .expect("started");
}

/// From its first answer on: it does not know of the maintenance until its copy of the control
/// plane is confirmed.
#[then("that node takes no new object at any moment")]
async fn then_never(w: &mut KisekiWorld) {
    let (http, bucket) = (client(w), w.maintained.buckets[0].clone());
    let deadline = Instant::now() + PATIENCE;
    let mut knows = None;
    while knows.is_none_or(|since: Instant| since.elapsed() < Duration::from_secs(3)) {
        assert!(Instant::now() < deadline, "node-3 does not serve again");
        let new = url(w, 3, &format!("{bucket}/{}", uuid::Uuid::new_v4().simple()));
        if let Ok(got) = http.put(new).body(content("new")).send().await {
            let status = got.status().as_u16();
            assert!(!got.status().is_success(), "node-3 took a write: {status}");
        }
        let there = http
            .get(url(w, 3, &format!("{bucket}/from-3")))
            .send()
            .await;
        if there.is_ok_and(|got| got.status().is_success()) {
            knows.get_or_insert_with(Instant::now);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    refuses(w, 3, &bucket).await;
    serves(w, 3, &bucket).await;
}

#[when("the cluster admin ends the maintenance")]
async fn when_off(w: &mut KisekiWorld) {
    maintenance(w, &["off"]);
    let now = maintenance(w, &["show"]);
    assert_eq!(now["cluster"], false, "{now}");
}

async fn takes(w: &KisekiWorld, node: u64, bucket: &str) {
    let name = format!("{bucket}/{}", uuid::Uuid::new_v4().simple());
    let put = client(w).put(url(w, node, &name)).body(content("again"));
    succeeds("PUT", put).await;
    succeeds("DELETE", client(w).delete(url(w, node, &name))).await;
}

#[then("every node takes writes again")]
async fn then_again(w: &mut KisekiWorld) {
    for node in NODES {
        for bucket in w.maintained.buckets.clone() {
            takes(w, node, &bucket).await;
        }
    }
}

#[then("with the shard of one bucket in maintenance, every node refuses writes to it only")]
async fn then_one(w: &mut KisekiWorld) {
    let [one, other] = &w.maintained.buckets.clone()[..] else {
        panic!("two buckets");
    };
    let shard = shard_of(w, one).await;
    let now = maintenance(w, &["on", "--shard", &shard]);
    assert_eq!(now["shards"], serde_json::json!([shard]), "{now}");
    assert_eq!(
        (&now["cluster"], &now["done"]),
        (&false.into(), &true.into()),
        "{now}"
    );
    for node in NODES {
        refuses(w, node, one).await;
        serves(w, node, one).await;
        takes(w, node, other).await;
    }
    maintenance(w, &["off", "--shard", &shard]);
    takes(w, 1, one).await;
}
