//! I-L10, ADR-033 §1a: a tenant's admin makes a bucket that begins with several shards, within what
//! a cluster admin allows, with `kiseki-admin` and real servers.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use cucumber::{given, then, when};
use kiseki_common::ids::OrgId;

use super::multi_node::cluster;
use super::multi_node_admin::tenant_audit_events;
use super::native_gateway::tenant_https;
use super::s3_keys::{admin, admin_with, rights_file, OPEN};
use crate::KisekiWorld;

const PATIENCE: Duration = Duration::from_secs(60);
const NODES: [u64; 3] = [1, 2, 3];

/// A tenant and its bucket.
#[derive(Clone, Debug, Default)]
pub struct FirstShards {
    tenant: String,
    bucket: String,
}

fn asked(w: &KisekiWorld, words: &[&str]) -> Result<serde_json::Value, String> {
    let FirstShards { tenant, bucket } = &w.first_shards;
    let words = [&["bucket", "make", bucket], words].concat();
    admin(w, tenant, 1, &words)
}

/// By a cluster admin.
fn bounds(w: &KisekiWorld, words: &[&str]) {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let ops = certs.mint_admin_cert("ops");
    let words = [&["shards", "bounds", &w.first_shards.tenant], words].concat();
    admin_with(w, &ops, 0, &words).expect("shards bounds");
}

#[given("a tenant whose admin gets no bucket with four shards, since nobody set bounds for it")]
async fn given_tenant(w: &mut KisekiWorld) {
    w.first_shards = FirstShards {
        tenant: uuid::Uuid::new_v4().to_string(),
        bucket: format!("wide-{}", uuid::Uuid::new_v4().simple()),
    };
    let refused = asked(w, &["shards=4"]).expect_err("without bounds");
    assert!(refused.contains("a cluster admin sets them"), "{refused}");
    // Nor can the tenant's admin set them.
    let tenant = w.first_shards.tenant.clone();
    let own = ["shards", "bounds", &tenant, "min=1", "max=64"];
    let refused = admin(w, &tenant, 0, &own).expect_err("by a tenant's admin");
    assert!(refused.contains("cluster admin role"), "{refused}");
}

#[when("a cluster admin allows the tenant two to six shards for a bucket")]
async fn when_bounds(w: &mut KisekiWorld) {
    bounds(w, &["min=2", "max=6"]);
    let tenant = w.first_shards.tenant.clone();
    let shown = admin(w, &tenant, 2, &["shards", "bounds", "show"]).expect("shards bounds show");
    assert_eq!(shown, serde_json::json!({"min": 2, "max": 6}));
}

#[then("its admin gets no bucket with seven shards or with one, and one with four")]
async fn then_made(w: &mut KisekiWorld) {
    for (shards, why) in [("shards=7", "at most 6 shards"), ("shards=1", "shards=2")] {
        let refused = asked(w, &[shards]).expect_err(shards);
        assert!(refused.contains(why), "{refused}");
    }
    let made = asked(w, &["shards=4", "keep"]).expect("bucket make");
    assert_eq!(made["shards"], 4, "{made}");
    assert_eq!(made["kept"], true, "{made}");
    assert_eq!(made["without_leader"], serde_json::json!([]), "{made}");
    let again = asked(w, &["shards=5"]).expect_err("it is there");
    assert!(again.contains("with 4 shards; they are kept"), "{again}");
}

#[then("every node has the four shards of it, and more than one node leads them")]
async fn then_shards(w: &mut KisekiWorld) {
    let bucket = w.first_shards.bucket.as_bytes();
    let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, bucket).to_string();
    let deadline = Instant::now() + PATIENCE;
    for node in NODES {
        let node = cluster(w).node(node);
        let url = node.admin_url("admin/topology/shards");
        loop {
            let map = node.http.get(&url).send().await.expect("an answer");
            let map: serde_json::Value = map.json().await.expect("JSON");
            let all = map["shards"].as_array().expect("shards").iter();
            let own: Vec<_> = all.filter(|s| s["namespace_id"] == id.as_str()).collect();
            let leaders = own.iter().filter_map(|s| s["leader_id"].as_u64());
            let (count, leaders) = (leaders.clone().count(), leaders.collect::<BTreeSet<_>>());
            if own.len() == 4 && count == 4 && leaders.len() > 1 {
                let starts = own.iter().map(|s| s["range_start"].to_string());
                assert_eq!(starts.collect::<BTreeSet<_>>().len(), 4, "{own:?}");
                break;
            }
            assert!(Instant::now() < deadline, "{own:?}");
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

#[then("a client of the tenant writes objects into it once its admin lets it, and reads them from every node")]
async fn then_used(w: &mut KisekiWorld) {
    let FirstShards { tenant, bucket } = w.first_shards.clone();
    let id = OrgId(uuid::Uuid::parse_str(&tenant).unwrap());
    let client = tenant_https(cluster(w), id).expect("a client");
    let url = |node: u64, n: u32| {
        let port = cluster(w).node(node).ports.s3_http;
        format!("https://localhost:{port}/{bucket}/object-{n}")
    };
    // Whoever made it has no right to data by that, and gave none to others.
    let shut = client.put(url(1, 0)).body("shut").send().await;
    assert_eq!(shut.expect("an answer").status().as_u16(), 403);
    let open = rights_file(&format!("{OPEN}\n"));
    let path = open.path().to_str().expect("a path");
    admin(w, &tenant, 0, &["rights", "set", &bucket, path]).expect("rights set");
    let deadline = Instant::now() + PATIENCE;
    let answered = |ask: reqwest::RequestBuilder| async move {
        loop {
            let got = ask.try_clone().unwrap().send().await.expect("an answer");
            let status = got.status().as_u16();
            if got.status().is_success() {
                return got.text().await.expect("the content");
            }
            // The node may not have the rights, or the object, yet.
            let again = matches!(status, 403 | 404 | 503) && Instant::now() < deadline;
            assert!(again, "{status}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    // Enough for each shard to have some.
    for n in 0..24 {
        let node = NODES[n as usize % 3];
        answered(client.put(url(node, n)).body(format!("content {n}"))).await;
    }
    for node in NODES {
        for n in 0..24 {
            let read = answered(client.get(url(node, n))).await;
            assert_eq!(read, format!("content {n}"), "from node-{node}");
        }
    }
}

#[then("the tenant's audit trail has the bounds, and who made the bucket with how many shards")]
async fn then_recorded(w: &mut KisekiWorld) {
    let tenant = w.first_shards.tenant.clone();
    let events = tenant_audit_events(cluster(w).node(2), &tenant).await;
    let all: Vec<String> = events.iter().map(ToString::to_string).collect();
    let about = |what: &str| {
        let found = all.iter().filter(|e| e.contains(what));
        found.cloned().collect::<Vec<_>>()
    };
    let set = about("SetShardBounds, min=2, max=6: applied");
    assert_eq!(set.len(), 1, "{all:?}");
    let made = about("the tenant's admin");
    assert_eq!(made.len(), 2, "requested, and applied: {all:?}");
    assert!(made.iter().all(|e| e.contains("4 shards")), "{made:?}");
    bounds(w, &["off"]);
}
