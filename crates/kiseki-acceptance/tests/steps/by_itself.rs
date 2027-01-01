//! I-L6, I-L11, I-SF4, ADR-033 §3b: real servers split shards that nobody asked to be split.
//! I-L13, ADR-034 §4a: and merge them.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cucumber::{given, then, when};
use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::native as np;
use kiseki_proto::v1::native::gateway_data_service_client::GatewayDataServiceClient;

use super::cluster_harness::{acquire_own, ClusterHarness};
use super::mtls_certs::MtlsCerts;
use super::multi_node::{cluster, post_to_control_leader};
use super::multi_node_admin::{audit_events_on_node, mtls_storage_admin};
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
    pub(super) tenant: uuid::Uuid,
    pub(super) buckets: Vec<(String, Vec<String>)>,
    /// The shards that were merged into others, in that order.
    merged: Vec<String>,
}

fn id_of(bucket: &str) -> uuid::Uuid {
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, bucket.as_bytes())
}

/// Sends until the node has the bucket and its rights, and no split is in the way.
pub(super) async fn answered(ask: reqwest::RequestBuilder) -> reqwest::Response {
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

pub(super) fn url(w: &KisekiWorld, node: u64, bucket: &str, name: &str) -> String {
    let port = cluster(w).node(node).ports.s3_http;
    format!("https://localhost:{port}/{bucket}/{name}")
}

pub(super) fn client(w: &KisekiWorld) -> reqwest::Client {
    tenant_https(cluster(w), OrgId(w.by_itself.tenant)).expect("a client")
}

/// A new bucket with one shard and so many objects.
async fn bucket(w: &mut KisekiWorld, objects: usize) -> String {
    bucket_in(w, 1, objects).await
}

pub(super) async fn bucket_in(w: &mut KisekiWorld, shards: u32, objects: usize) -> String {
    let bucket = format!("splits-{}", uuid::Uuid::new_v4().simple());
    let tenant = w.by_itself.tenant.to_string();
    let create = serde_json::json!({
        "namespace_id": id_of(&bucket).to_string(),
        "tenant_id": tenant,
        "shards": shards,
    });
    post_to_control_leader(w, "admin/topology/namespaces", &create).await;
    let open = rights_file(&format!("{OPEN}\n"));
    let path = open.path().to_str().expect("a path");
    let args = ["rights", "set", &bucket, path];
    let deadline = Instant::now() + PATIENCE;
    while let Err(e) = admin(w, &tenant, 0, &args) {
        // So does a new shard until it has a leader.
        let is_early = e.contains("Unavailable") && Instant::now() < deadline;
        assert!(is_early, "rights set: {e}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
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
pub(super) async fn shards(w: &KisekiWorld, node: u64, bucket: &str) -> BTreeSet<String> {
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

pub(super) fn ops(w: &KisekiWorld, args: &[&str]) -> Result<serde_json::Value, String> {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let ops = certs.mint_admin_cert("ops-splits");
    let args: Vec<&str> = std::iter::once("shards")
        .chain(args.iter().copied())
        .collect();
    admin_with(w, &ops, 0, &args)
}

/// Sets every limit, those that are not named so high that nothing comes to them.
pub(super) fn limits(w: &KisekiWorld, named: &[(&str, u64)]) {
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
        ..ByItself::default()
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
    let last = w.by_itself.buckets[2].0.clone();
    directory(w, &last).await;
}

/// Makes a directory in `bucket`, as a mount does.
async fn directory(w: &KisekiWorld, bucket: &str) {
    let tenant = OrgId(w.by_itself.tenant);
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let cert = certs.mint_kiseki_tenant_cert(&tenant.0.to_string());
    let channel = dial_node(cluster(w), 2, &cert.cert_pem, &cert.key_pem).await;
    let ask = np::MkdirRequest {
        control: Some(ctrl(tenant, None, "")),
        namespace_id: Some(ns_id(NamespaceId(id_of(bucket)))),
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
    let told = sum_of(w, r#"kiseki_shards_not_split{reason="file_system"}"#).await;
    assert_eq!(told, 1, "one node leads the control plane");
}

/// What all nodes together say of a metric.
async fn sum_of(w: &KisekiWorld, metric: &str) -> u64 {
    let mut sum = 0;
    for node in NODES {
        let node = cluster(w).node(node);
        let said = node.http.get(node.admin_url("metrics")).send().await;
        let said = said.expect("an answer").text().await.expect("text");
        let values = said.lines().filter_map(|l| l.strip_prefix(metric));
        sum += values
            .map(|v| v.trim().parse::<u64>().expect("a number"))
            .sum::<u64>();
    }
    sum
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
    all_are_made(w, "split of shard", &requested, 1).await;
}

/// Waits until the audit log has at least so many requests that end like that, and that each was
/// carried out. "split of shard X into Y", and what of it.
async fn all_are_made(w: &KisekiWorld, kind: &str, requested: &str, at_least: usize) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let mut said = BTreeSet::new();
        for node in cluster(w).running_nodes() {
            let events = audit_events_on_node(node).await;
            let text = events.iter().filter_map(|e| e["description"].as_str());
            said.extend(text.filter(|t| t.contains(kind)).map(str::to_owned));
        }
        let asked = said.iter().filter_map(|t| t.strip_suffix(requested));
        let asked: Vec<&str> = asked.collect();
        let is_made = |asked: &&str| said.contains(&format!("{asked}: made"));
        if asked.len() >= at_least && asked.iter().all(is_made) {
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
    let (mut before, mut looked) = (1, Instant::now());
    while before < 5 {
        let now = shards(w, 1, first).await.len();
        // On a machine that is busy a second split can have begun and ended since the last look.
        let since = looked.elapsed();
        let missed = since > Duration::from_secs(1);
        assert!(
            now <= before + 1 || missed,
            "{before} shards, then {now} after {since:?}"
        );
        (before, looked) = (now, Instant::now());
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

/// More than three nodes need, by four.
const PLENTY: u32 = 9;

#[given("three buckets with 9 shards and few objects, of which the tenant's admin keeps the shards of the second, and the third has a directory")]
async fn given_plenty(w: &mut KisekiWorld) {
    limits(w, &[]);
    for _ in 0..3 {
        bucket_in(w, PLENTY, 9).await;
    }
    let [_, kept, files] = [0, 1, 2].map(|n| w.by_itself.buckets[n].0.clone());
    directory(w, &files).await;
    let tenant = w.by_itself.tenant.to_string();
    admin(w, &tenant, 0, &["shards", "keep", &kept, "on"]).expect("shards keep on");
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let ops = certs.mint_admin_cert("ops-splits");
    let refused = admin_with(w, &ops, 0, &["shards", "keep", &kept, "off"]);
    refused.expect_err("only the tenant's admin says so");
}

#[then("no shard of them is merged, as a day is not over")]
async fn then_none_merged(w: &mut KisekiWorld) {
    for (bucket, _) in &w.by_itself.buckets {
        keeps_shards(w, bucket, PLENTY as usize, Duration::from_secs(1)).await;
    }
}

#[when("the cluster admin sets that an hour is enough")]
async fn when_an_hour(w: &mut KisekiWorld) {
    ops(w, &["merges", "after=1"]).expect("shards merges");
    let shown = ops(w, &["by-itself", "show"]).expect("shards by-itself show");
    let of = |what: &str| shown[what].as_u64();
    let now = (of("merges_below_pct"), of("merges_after_hours"));
    assert_eq!(now, (Some(25), Some(1)));
}

#[then("the first bucket keeps the five shards that three nodes need, and the others have nine")]
async fn then_five_are_left(w: &mut KisekiWorld) {
    let [first, kept, files] = [0, 1, 2].map(|n| w.by_itself.buckets[n].0.clone());
    has_shards(w, &first, 5).await;
    keeps_shards(w, &first, 5, Duration::from_secs(15)).await;
    for bucket in [kept, files] {
        keeps_shards(w, &bucket, PLENTY as usize, Duration::from_secs(1)).await;
    }
}

#[then("no merged shard is left open, and a metric tells of the bucket with the directory")]
async fn then_closed(w: &mut KisekiWorld) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let open = sum_of(w, "kiseki_merged_shards_open").await;
        let files = sum_of(w, r#"kiseki_shards_not_merged{reason="file_system"}"#).await;
        // All pairs of nine shards.
        if (open, files) == (0, 8) {
            return;
        }
        let late = Instant::now() > deadline;
        assert!(!late, "{open} are open, {files} pairs are held back");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[then("the audit log has the request of each merge and its outcome")]
async fn then_merges_on_record(w: &mut KisekiWorld) {
    let requested = ": requested by the cluster itself, because both are quiet";
    all_are_made(w, "merge of shard", requested, 4).await;
}

#[given("a bucket with 7 shards and objects in each of them")]
async fn given_seven(w: &mut KisekiWorld) {
    limits(w, &[]);
    bucket_in(w, 7, 60).await;
}

/// Merges `lower` into `upper`, and waits until the map has it.
async fn merges(w: &mut KisekiWorld, lower: &str, upper: &str) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let ask = pb::MergeShardsRequest {
            left_shard_id: lower.to_owned(),
            right_shard_id: upper.to_owned(),
        };
        let mut admin = mtls_storage_admin(cluster(w), 1).await;
        let Err(why) = admin.merge_shards(ask).await else {
            break;
        };
        assert!(Instant::now() < deadline, "MergeShards: {why}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    w.by_itself.merged.push(lower.to_owned());
}

/// The shards of the bucket in the order of their keys, as the node's map has them.
async fn in_order(w: &KisekiWorld, node: u64) -> Vec<String> {
    let node = cluster(w).node(node);
    let told = node.http.get(node.admin_url("admin/topology/shards"));
    let told = told.send().await.expect("an answer");
    let told: serde_json::Value = told.json().await.expect("JSON");
    let id = id_of(&w.by_itself.buckets[0].0).to_string();
    let all = told["shards"].as_array().expect("shards").iter();
    let of = all.filter(|s| s["namespace_id"] == id.as_str());
    let text = |v: &serde_json::Value| v.as_str().expect("text").to_owned();
    let mut of: Vec<(String, String)> = of
        .map(|s| (text(&s["range_start"]), text(&s["shard_id"])))
        .collect();
    of.sort();
    of.into_iter().map(|(_, shard)| shard).collect()
}

#[when("node-3 is stopped and the cluster admin merges the first shard into the second")]
async fn when_merged(w: &mut KisekiWorld) {
    let guard = w.cluster.cluster_guard.as_mut().expect("a cluster");
    guard.stop_node(3).await.expect("node-3 stops");
    let shards = in_order(w, 1).await;
    merges(w, &shards[0], &shards[1]).await;
}

/// Whether the node has the shard open.
async fn is_open(w: &KisekiWorld, node: u64, shard: &str) -> bool {
    let node = cluster(w).node(node);
    let path = format!("cluster/shards/{shard}/leader");
    let said = node.http.get(node.admin_url(&path)).send().await;
    let status = said.expect("an answer").status().as_u16();
    assert!(matches!(status, 200 | 404), "{status}");
    status == 200
}

#[then("the running nodes keep the first shard open")]
async fn then_kept(w: &mut KisekiWorld) {
    let first = w.by_itself.merged[0].clone();
    // That is as long as 15 minutes.
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        for node in [1, 2] {
            assert!(is_open(w, node, &first).await, "node-{node}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[when("node-3 is started again")]
async fn when_started(w: &mut KisekiWorld) {
    let guard = w.cluster.cluster_guard.as_mut().expect("a cluster");
    guard.restart_node(3).await.expect("node-3 starts");
}

/// Everything below `dir` with the id in its name.
fn files_of(dir: &std::path::Path, id: &str) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    // A file can go while this looks.
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if entry.file_name().to_string_lossy().contains(id) {
            found.push(path);
        } else if path.is_dir() {
            found.extend(files_of(&path, id));
        }
    }
    found
}

#[then(regex = r"^no node has the (first|second) shard or a file of it$")]
async fn then_gone(w: &mut KisekiWorld, which: String) {
    let shard = w.by_itself.merged[usize::from(which == "second")].clone();
    let deadline = Instant::now() + PATIENCE;
    for node in NODES {
        loop {
            let open = is_open(w, node, &shard).await;
            let files = files_of(cluster(w).node(node).data_dir.path(), &shard);
            if !open && files.is_empty() {
                break;
            }
            assert!(Instant::now() < deadline, "node-{node}: {open}, {files:?}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

/// The upper half is a shard that was split from the lower one, which then goes.
#[when("the cluster admin splits the second shard and merges its lower half into the upper one")]
async fn when_split_and_merged(w: &mut KisekiWorld) {
    let bucket = w.by_itself.buckets[0].0.clone();
    let second = in_order(w, 1).await[0].clone();
    let ask = pb::SplitShardRequest {
        shard_id: second.clone(),
        pivot_key: String::new(),
    };
    // Any node can be asked, so one that does not lead the shard is.
    let mut leader = None;
    while leader.is_none() {
        let node = cluster(w).node(1);
        let path = format!("cluster/shards/{second}/leader");
        let said = node.http.get(node.admin_url(&path)).send().await;
        let said: serde_json::Value = said.expect("an answer").json().await.expect("JSON");
        leader = said["leader_id"].as_u64();
    }
    let node = NODES.into_iter().find(|n| Some(*n) != leader);
    let mut admin = mtls_storage_admin(cluster(w), node.expect("a node")).await;
    admin.split_shard(ask).await.expect("SplitShard");
    has_shards(w, &bucket, 7).await;
    let now = in_order(w, 1).await;
    assert_eq!(now[0], second);
    merges(w, &second, &now[1]).await;
    has_shards(w, &bucket, 6).await;
}

#[when("each node is restarted in turn")]
async fn when_restarted(w: &mut KisekiWorld) {
    let guard = w.cluster.cluster_guard.as_mut().expect("a cluster");
    for node in NODES {
        guard.stop_node(node).await.expect("it stops");
        guard.restart_node(node).await.expect("it starts");
    }
}

#[then("objects are replaced and deleted on every node")]
async fn then_changed(w: &mut KisekiWorld) {
    let (bucket, mut names) = w.by_itself.buckets.remove(0);
    let http = client(w);
    for (name, node) in names.iter().zip(NODES.into_iter().cycle()).take(12) {
        let put = http.put(url(w, node, &bucket, name)).body(name.clone());
        answered(put).await;
    }
    let gone = names.split_off(48);
    for (name, node) in gone.iter().zip(NODES.into_iter().cycle()) {
        answered(http.delete(url(w, node, &bucket, name))).await;
    }
    for name in &gone {
        for node in NODES {
            let deadline = Instant::now() + PATIENCE;
            loop {
                let got = http.get(url(w, node, &bucket, name)).send().await;
                let status = got.expect("an answer").status().as_u16();
                if status == 404 {
                    break;
                }
                assert!(Instant::now() < deadline, "node-{node}: {name}: {status}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
    w.by_itself.buckets.push((bucket, names));
}

#[then("the audit log says that both shards were closed")]
async fn then_closed_on_record(w: &mut KisekiWorld) {
    let deadline = Instant::now() + PATIENCE;
    for shard in &w.by_itself.merged {
        let begins = format!("shard {shard}, merged into ");
        loop {
            let mut said = Vec::new();
            for node in cluster(w).running_nodes() {
                let events = audit_events_on_node(node).await;
                let text = events.iter().filter_map(|e| e["description"].as_str());
                said.extend(text.map(str::to_owned));
            }
            let closed = |t: &String| t.starts_with(&begins) && t.ends_with(": closed");
            if said.iter().any(closed) {
                break;
            }
            assert!(Instant::now() < deadline, "{shard}: {said:#?}");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}
