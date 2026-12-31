//! I-L6, I-L11, I-SF4, ADR-033 §3b: real servers split shards that nobody asked to be split.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cucumber::{given, then, when};
use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_proto::v1::native as np;
use kiseki_proto::v1::native::gateway_data_service_client::GatewayDataServiceClient;

use super::cluster_harness::{acquire_own, ClusterHarness};
use super::mtls_certs::MtlsCerts;
use super::multi_node::{cluster, post_to_control_leader};
use super::multi_node_admin::audit_events_on_node;
use super::native_gateway::{ctrl, dial_node, ns_id, tenant_https};
use super::s3_keys::{admin, admin_with, rights_file, OPEN};
use crate::KisekiWorld;

const PATIENCE: Duration = Duration::from_secs(90);
const NODES: [u64; 3] = [1, 2, 3];
/// A wait of two hours is so long here, and a minute 200 ms.
const FASTER: u32 = 300;
const FIRST_WAIT: Duration = Duration::from_secs(24);
/// A million objects are so many here.
const SMALLER: u64 = 50_000;
const CEILING: usize = 20;
/// Too much for one shard, and not for one of two.
const MANY: usize = 36;
/// So much that nothing comes to it. A shard may have 40 objects at most here.
const NEVER: u64 = 1 << 50;
const MOST_OBJECTS: u64 = 2_000_000;

/// A tenant, and its buckets with the names of the objects in them.
#[derive(Clone, Debug, Default)]
pub struct ByItself {
    tenant: uuid::Uuid,
    buckets: Vec<(String, Vec<String>)>,
}

fn id_of(bucket: &str) -> uuid::Uuid {
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, bucket.as_bytes())
}

/// Sends until the node has the bucket and its rights, and no split is in the way.
async fn answered(ask: reqwest::RequestBuilder) -> reqwest::Response {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let got = ask.try_clone().unwrap().send().await.expect("an answer");
        let status = got.status().as_u16();
        if !matches!(status, 403 | 404 | 503) || Instant::now() > deadline {
            assert!(
                got.status().is_success(),
                "{status}: {:?}",
                got.text().await
            );
            return got;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn url(w: &KisekiWorld, node: u64, bucket: &str, name: &str) -> String {
    let port = cluster(w).node(node).ports.s3_http;
    format!("https://localhost:{port}/{bucket}/{name}")
}

fn client(w: &KisekiWorld) -> reqwest::Client {
    tenant_https(cluster(w), OrgId(w.by_itself.tenant)).expect("a client")
}

/// A new bucket with one shard and so many objects.
async fn bucket(w: &mut KisekiWorld, objects: usize) -> String {
    let bucket = format!("splits-{}", uuid::Uuid::new_v4().simple());
    let tenant = w.by_itself.tenant.to_string();
    let create = serde_json::json!({
        "namespace_id": id_of(&bucket).to_string(),
        "tenant_id": tenant,
        "shards": 1,
    });
    post_to_control_leader(w, "admin/topology/namespaces", &create).await;
    let open = rights_file(&format!("{OPEN}\n"));
    let path = open.path().to_str().expect("a path");
    admin(w, &tenant, 0, &["rights", "set", &bucket, path]).expect("rights set");
    let names: Vec<String> = (0..objects).map(|n| format!("object-{n}")).collect();
    let http = client(w);
    for (name, node) in names.iter().zip(NODES.into_iter().cycle()) {
        let put = http.put(url(w, node, &bucket, name)).body(name.clone());
        answered(put).await;
    }
    w.by_itself.buckets.push((bucket.clone(), names));
    bucket
}

/// The shards of `bucket`, as the node's map has them.
async fn shards(w: &KisekiWorld, node: u64, bucket: &str) -> BTreeSet<String> {
    let node = cluster(w).node(node);
    let told = node
        .http
        .get(node.admin_url("admin/topology/shards"))
        .send();
    let told: serde_json::Value = told.await.expect("an answer").json().await.expect("JSON");
    let id = id_of(bucket).to_string();
    let all = told["shards"].as_array().expect("shards").iter();
    let of = all.filter(|s| s["namespace_id"] == id.as_str());
    of.map(|s| s["shard_id"].as_str().unwrap().to_owned())
        .collect()
}

/// Waits until every node's map has so many shards of `bucket`.
async fn has_shards(w: &KisekiWorld, bucket: &str, count: usize) {
    let deadline = Instant::now() + PATIENCE;
    for node in NODES {
        loop {
            let now = shards(w, node, bucket).await.len();
            if now == count {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "node-{node}: {now} shards, not {count}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// No node has anything but so many shards of `bucket` for a while.
async fn keeps_shards(w: &KisekiWorld, bucket: &str, count: usize, while_: Duration) {
    let until = Instant::now() + while_;
    while Instant::now() < until {
        for node in NODES {
            assert_eq!(shards(w, node, bucket).await.len(), count, "node-{node}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn all_objects_are_there(w: &KisekiWorld) {
    let http = client(w);
    for (bucket, names) in &w.by_itself.buckets {
        for node in NODES {
            for name in names {
                let got = answered(http.get(url(w, node, bucket, name))).await;
                assert_eq!(got.text().await.unwrap(), *name, "{bucket} on node-{node}");
            }
        }
    }
}

fn ops(w: &KisekiWorld, args: &[&str]) -> Result<serde_json::Value, String> {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let ops = certs.mint_admin_cert("ops-splits");
    let args: Vec<&str> = std::iter::once("shards")
        .chain(args.iter().copied())
        .collect();
    admin_with(w, &ops, 0, &args)
}

/// Sets every limit, those that are not named so high that nothing comes to them.
fn limits(w: &KisekiWorld, named: &[(&str, u64)]) {
    let all = ["objects", "bytes", "writes", "floor-from"].map(|what| {
        let set = named.iter().find(|(name, _)| *name == what);
        let most = if what == "objects" {
            MOST_OBJECTS
        } else {
            NEVER
        };
        format!("{what}={}", set.map_or(most, |(_, to)| *to))
    });
    let mut args = vec!["limits"];
    args.extend(all.iter().map(String::as_str));
    ops(w, &args).expect("shards limits");
}

#[given("a cluster of 3 nodes that split shards by themselves, with hours that take seconds")]
async fn given_cluster(w: &mut KisekiWorld) {
    let pace = format!("{FASTER},{SMALLER}");
    let env = [
        ("KISEKI_TEST_SHARDS_BY_ITSELF", pace.as_str()),
        ("KISEKI_AUDIT_CROSS_TENANT_READ", "1"),
    ];
    let env = env.map(|(name, value)| (name.to_owned(), value.to_owned()));
    let certs = Arc::new(MtlsCerts::generate(&NODES));
    let start = || ClusterHarness::start_mtls_with(3, certs, env.to_vec());
    let arc = acquire_own("splits by themselves", start).await;
    w.cluster.cluster_guard = Some(arc.expect("a cluster").lock_owned().await);
    w.by_itself = ByItself {
        tenant: uuid::Uuid::new_v4(),
        buckets: vec![],
    };
}

#[given("a cluster admin has turned that off with kiseki-admin")]
async fn given_off(w: &mut KisekiWorld) {
    ops(w, &["by-itself", "off"]).expect("shards by-itself off");
    limits(w, &[("objects", 1_000_000)]);
    let shown = ops(w, &["by-itself", "show"]).expect("shards by-itself show");
    assert_eq!(
        (&shown["on"], &shown["objects"]),
        (&false.into(), &1_000_000.into())
    );
    for (objects, why) in [
        ("9999", "less than 10000"),
        ("2000001", "more than 2000000"),
    ] {
        let refused = ops(w, &["limits", &format!("objects={objects}")]).expect_err(why);
        assert!(refused.contains(&format!("may not be {why}")), "{refused}");
    }
    let own = admin(
        w,
        &w.by_itself.tenant.to_string(),
        0,
        &["shards", "by-itself", "off"],
    );
    own.expect_err("a tenant's admin turns it");
}

#[given("a bucket with too many objects for one shard, one with few, and one with too many and a directory")]
async fn given_buckets(w: &mut KisekiWorld) {
    for objects in [MANY, CEILING - 1, MANY] {
        bucket(w, objects).await;
    }
    let tenant = OrgId(w.by_itself.tenant);
    let (last, _) = &w.by_itself.buckets[2];
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let cert = certs.mint_kiseki_tenant_cert(&tenant.0.to_string());
    let channel = dial_node(cluster(w), 2, &cert.cert_pem, &cert.key_pem).await;
    let ask = np::MkdirRequest {
        control: Some(ctrl(tenant, None, "")),
        namespace_id: Some(ns_id(NamespaceId(id_of(last)))),
        parent: Some(np::Node {
            kind: np::NodeKind::Root.into(),
            id: vec![],
        }),
        name: "directory".into(),
        ..np::MkdirRequest::default()
    };
    let mut files = GatewayDataServiceClient::new(channel.expect("the native port"));
    let deadline = Instant::now() + PATIENCE;
    while let Err(why) = files.mkdir(ask.clone()).await {
        let again = why.code() == tonic::Code::Unavailable && Instant::now() < deadline;
        assert!(again, "a directory: {why}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[then("no shard of them is split")]
async fn then_none(w: &mut KisekiWorld) {
    for (bucket, _) in &w.by_itself.buckets {
        keeps_shards(w, bucket, 1, Duration::from_secs(2)).await;
    }
}

#[when("the cluster admin turns it on again")]
async fn when_on(w: &mut KisekiWorld) {
    ops(w, &["by-itself", "on"]).expect("shards by-itself on");
}

#[then("the first bucket has two shards on every node, and the others have one")]
async fn then_two(w: &mut KisekiWorld) {
    let names: Vec<&str> = w
        .by_itself
        .buckets
        .iter()
        .map(|(b, _)| b.as_str())
        .collect();
    has_shards(w, names[0], 2).await;
    for (bucket, count) in names.into_iter().zip([2, 1, 1]) {
        keeps_shards(w, bucket, count, Duration::from_secs(2)).await;
    }
}

#[then("a metric tells of the bucket with the directory")]
async fn then_metric(w: &mut KisekiWorld) {
    let mut told = 0;
    for node in NODES {
        let node = cluster(w).node(node);
        let said = node.http.get(node.admin_url("metrics")).send().await;
        let said = said.expect("an answer").text().await.expect("text");
        let line = r#"kiseki_shards_not_split{reason="file_system"} 1"#;
        told += said.lines().filter(|l| *l == line).count();
    }
    assert_eq!(told, 1, "one node leads the control plane");
}

#[then("every object is read from every node")]
async fn then_read(w: &mut KisekiWorld) {
    all_objects_are_there(w).await;
}

#[then(
    regex = r"^the audit log has the request, because of the (objects|nodes|writes), and the outcome$"
)]
async fn then_audited(w: &mut KisekiWorld, why: String) {
    let requested = format!(": requested by the cluster itself, because of its {why}");
    let deadline = Instant::now() + PATIENCE;
    loop {
        let mut said = BTreeSet::new();
        for node in cluster(w).running_nodes() {
            let events = audit_events_on_node(node).await;
            let text = events.iter().filter_map(|e| e["description"].as_str());
            said.extend(
                text.filter(|t| t.contains("split of shard"))
                    .map(str::to_owned),
            );
        }
        // "split of shard X into Y", and what of it.
        let splits = said.iter().filter_map(|t| t.strip_suffix(&requested));
        let splits: Vec<&str> = splits.collect();
        let is_made = |split: &&str| said.contains(&format!("{split}: made"));
        if !splits.is_empty() && splits.iter().all(is_made) {
            return;
        }
        assert!(Instant::now() < deadline, "{said:#?}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[given("a bucket with a few objects, and one with a single object")]
async fn given_few(w: &mut KisekiWorld) {
    limits(w, &[("floor-from", 100_000)]);
    for objects in [5, 1] {
        bucket(w, objects).await;
    }
}

#[then("the first bucket gets five shards for three nodes, one split at a time, and the other keeps one")]
async fn then_five(w: &mut KisekiWorld) {
    let (first, second) = (&w.by_itself.buckets[0].0, &w.by_itself.buckets[1].0);
    let deadline = Instant::now() + PATIENCE;
    let mut before = 1;
    while before < 5 {
        let now = shards(w, 1, first).await.len();
        assert!(now <= before + 1, "{before} shards, then {now}");
        before = now;
        assert!(Instant::now() < deadline, "{now} shards");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    has_shards(w, first, 5).await;
    keeps_shards(w, first, 5, Duration::from_secs(3)).await;
    keeps_shards(w, second, 1, Duration::from_millis(1)).await;
}

/// Writes one name all the time until `count` shards are there, and returns when that was.
async fn written_until(w: &KisekiWorld, bucket: &str, count: usize) -> Instant {
    let http = client(w);
    let deadline = Instant::now() + PATIENCE;
    loop {
        answered(
            http.put(url(w, 1, bucket, "hot"))
                .body("written all the time"),
        )
        .await;
        let now = shards(w, 1, bucket).await.len();
        if now >= count {
            return Instant::now();
        }
        assert!(Instant::now() < deadline, "{now} shards, not {count}");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[when("one name of a bucket is written all the time, more than one shard is to take")]
async fn when_hot(w: &mut KisekiWorld) {
    limits(w, &[("writes", 1 << 20)]);
    bucket(w, 1).await;
}

#[then("its shard is split, the half that has the name is left alone for the first wait, and is then split again")]
async fn then_waits(w: &mut KisekiWorld) {
    let bucket = w.by_itself.buckets[0].0.clone();
    let first = written_until(w, &bucket, 2).await;
    let second = written_until(w, &bucket, 3).await;
    let waited = second - first;
    // The split itself takes a moment, and the node looks a few times a second.
    assert!(waited > FIRST_WAIT - Duration::from_secs(4), "{waited:?}");
}
