//! I-T2, ADR-025: what a tenant may store, set with `kiseki-admin` and asked for by real servers.

use std::time::{Duration, Instant};

use cucumber::{given, then, when};
use kiseki_common::ids::OrgId;

use super::helpers::upload_id_in;
use super::multi_node::cluster;
use super::multi_node_admin::tenant_audit_events;
use super::native_gateway::tenant_https;
use super::s3_keys::{admin, admin_says, admin_with, rights_file, OPEN};
use crate::KisekiWorld;

const PATIENCE: Duration = Duration::from_secs(60);
const CEILING: u64 = 1_000_000;
const LIMIT: u64 = 600_000;
const HALF: usize = 300_000;

/// A tenant and its bucket.
#[derive(Clone, Debug, Default)]
pub struct Bounded {
    tenant: uuid::Uuid,
    bucket: String,
}

fn client(w: &KisekiWorld) -> reqwest::Client {
    tenant_https(cluster(w), OrgId(w.bounded.tenant)).expect("a client")
}

fn url(w: &KisekiWorld, node: u64, name: &str) -> String {
    let port = cluster(w).node(node).ports.s3_http;
    format!("https://localhost:{port}/{}/{name}", w.bounded.bucket)
}

/// The answer to `ask`, asked again as long as the node has not the bucket, its rights or the
/// control plane's word yet.
async fn answer(ask: impl Fn() -> reqwest::RequestBuilder) -> (u16, String) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let got = ask().send().await.expect("an answer");
        let status = got.status().as_u16();
        let text = got.text().await.unwrap_or_default();
        if !matches!(status, 403 | 404 | 503) || Instant::now() > deadline {
            return (status, text);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn put(w: &KisekiWorld, node: u64, name: &str, len: usize) -> (u16, String) {
    answer(|| client(w).put(url(w, node, name)).body(vec![7; len])).await
}

fn assert_over((status, text): &(u16, String), what: &str) {
    assert_eq!(*status, 507, "{what}: {text}");
    assert!(
        text.contains("<Code>QuotaExceeded</Code>"),
        "{what}: {text}"
    );
}

#[given("a tenant with a bucket")]
async fn given_bucket(w: &mut KisekiWorld) {
    let tenant = uuid::Uuid::new_v4();
    let bucket = format!("bounded-{}", uuid::Uuid::new_v4().simple());
    let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, bucket.as_bytes());
    let create = serde_json::json!({
        "namespace_id": id.to_string(),
        "tenant_id": tenant.to_string(),
        "shards": 1,
    });
    super::multi_node::post_to_control_leader(w, "admin/topology/namespaces", &create).await;
    let open = rights_file(&format!("{OPEN}\n"));
    let path = open.path().to_str().expect("a path");
    admin(w, &tenant.to_string(), 0, &["rights", "set", &bucket, path]).expect("rights set");
    w.bounded = Bounded { tenant, bucket };
}

#[when("a cluster admin sets a ceiling for the tenant with kiseki-admin")]
async fn when_ceiling(w: &mut KisekiWorld) {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let ops = certs.mint_admin_cert("ops-quotas");
    let tenant = w.bounded.tenant.to_string();
    let to = format!("capacity={CEILING}");
    admin_with(w, &ops, 0, &["quota", "set", "tenant", &tenant, &to]).expect("a ceiling");
    let all = admin_with(w, &ops, 1, &["quota", "show", "--cluster"]).expect("the ceilings");
    let all = all.as_array().expect("a list").iter();
    let of: Vec<_> = all.filter(|c| c["tenant"] == tenant.as_str()).collect();
    assert_eq!(of.len(), 1, "{of:?}");
    assert_eq!(of[0]["ceiling"]["capacity"], CEILING);
    // How much a tenant has is not for the cluster's admin.
    let refused = admin_with(w, &ops, 1, &["quota", "show"]).expect_err("shown");
    assert!(refused.contains("tenant"), "{refused}");
}

#[when("the tenant's own admin, who cannot set more than that, sets less")]
async fn when_own(w: &mut KisekiWorld) {
    let tenant = w.bounded.tenant.to_string();
    let set = |to: u64| {
        let to = format!("capacity={to}");
        admin(w, &tenant, 1, &["quota", "set", &to])
    };
    let refused = set(CEILING + 1).expect_err("more than the ceiling");
    assert!(refused.contains("more than what holds"), "{refused}");
    set(LIMIT).expect("less than the ceiling");
    let shown = admin(w, &tenant, 2, &["quota", "show"]).expect("quota show");
    let of = |whose: &str| shown[whose]["capacity"].clone();
    let holds = (of("holds"), of("own"), of("ceiling"));
    assert_eq!(holds, (LIMIT.into(), LIMIT.into(), CEILING.into()));
    assert_eq!(shown["used"], 0);
}

#[then("half of what is left fits, and more than the rest is refused by every node")]
async fn then_refused(w: &mut KisekiWorld) {
    let first = put(w, 1, "first", HALF).await;
    assert_eq!(first.0, 200, "{}", first.1);
    let deadline = Instant::now() + PATIENCE;
    for node in 1..=3 {
        // The others know of the limit, and of the first object, a moment later.
        loop {
            let more = put(w, node, "more", HALF + 1).await;
            if more.0 != 200 {
                assert_over(&more, &format!("node-{node}"));
                break;
            }
            assert!(Instant::now() < deadline, "node-{node} refuses nothing");
            let gone = client(w).delete(url(w, node, "more")).send().await;
            assert!(gone.expect("an answer").status().is_success());
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

#[then("what one node has of an upload counts at the others")]
async fn then_parts(w: &mut KisekiWorld) {
    let begin = || client(w).post(format!("{}?uploads", url(w, 1, "parts")));
    let (status, text) = answer(begin).await;
    assert_eq!(status, 200, "{text}");
    let upload = upload_id_in(&text);
    let at: &KisekiWorld = w;
    let part = |number: u32, len: usize| {
        let to = format!(
            "{}?partNumber={number}&uploadId={upload}",
            url(w, 1, "parts")
        );
        answer(move || client(at).put(to.clone()).body(vec![9; len]))
    };
    let (status, text) = part(1, HALF - 10).await;
    assert_eq!(status, 200, "{text}");
    assert_over(&part(2, 11).await, "a second part");
    let deadline = Instant::now() + PATIENCE;
    loop {
        let other = put(w, 2, "beside", 11).await;
        if other.0 != 200 {
            assert_over(&other, "node-2");
            break;
        }
        assert!(Instant::now() < deadline, "node-2 never hears of it");
        let gone = client(w).delete(url(w, 2, "beside")).send().await;
        assert!(gone.expect("an answer").status().is_success());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let to = format!("{}?uploadId={upload}", url(w, 1, "parts"));
    let (status, text) = answer(|| client(w).delete(to.clone())).await;
    assert!(matches!(status, 200 | 204), "{status} {text}");
}

#[then("what is deleted makes room again, at another node too")]
async fn then_room(w: &mut KisekiWorld) {
    // What was given up at another node counts here for a second or two, and no longer.
    let began = Instant::now();
    loop {
        let second = put(w, 3, "second", HALF).await;
        if second.0 == 200 {
            break;
        }
        assert_over(&second, "node-3");
        assert!(began.elapsed() < Duration::from_secs(10), "still no room");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    eprintln!("quota: room again after {:?}", began.elapsed());
    assert_over(&put(w, 3, "third", 1).await, "it is full");
    let gone = answer(|| client(w).delete(url(w, 1, "first"))).await;
    assert!(matches!(gone.0, 200 | 204), "{gone:?}");
    // Node 3 makes sure that it is not behind before it refuses, but not each time.
    let deadline = Instant::now() + PATIENCE;
    loop {
        let third = put(w, 3, "third", HALF).await;
        if third.0 == 200 {
            break;
        }
        assert_over(&third, "node-3");
        assert!(Instant::now() < deadline, "there is no room yet");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[then("the tenant's admin sees how much is used, who was refused and who set the limits")]
async fn then_shown(w: &mut KisekiWorld) {
    let tenant = w.bounded.tenant.to_string();
    let deadline = Instant::now() + PATIENCE;
    loop {
        let shown = admin(w, &tenant, 0, &["quota", "show", &w.bounded.bucket]);
        let shown = shown.expect("quota show");
        let used = (&shown["used"], &shown["namespaces"][0]["used"]);
        if used == (&LIMIT.into(), &LIMIT.into()) {
            break;
        }
        assert!(Instant::now() < deadline, "{shown}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let own = certs.mint_tenant_admin_cert(&tenant);
    let from = "2020-01-01";
    let refused = loop {
        let read = ["operation-records", "read", from];
        // It ends with an error as long as some node has more to say.
        let (said, _) = super::s3_keys::admin_ends(w, &own, 0, &read);
        let records = said
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok());
        let over: Vec<_> = records.filter(|r| r["outcome"] == "over-quota").collect();
        let has = |operation: &str| over.iter().any(|r| r["operation"] == operation);
        if has("write") && has("upload-part") {
            break over;
        }
        assert!(Instant::now() < deadline + PATIENCE, "{said}");
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    for record in &refused {
        assert!(record["refusals"].as_u64() >= Some(1), "{record}");
        let principal = record["principal"].as_str().unwrap_or_default();
        assert!(principal.contains(&tenant), "{record}");
    }

    let events = tenant_audit_events(cluster(w).node(2), &tenant).await;
    let all: Vec<_> = events.iter().map(ToString::to_string).collect();
    let about: Vec<_> = all.iter().filter(|e| e.contains("SetQuota")).collect();
    for (whose, to) in [("the ceiling", CEILING), ("the tenant's own", LIMIT)] {
        let from = format!("SetQuota, {whose}, from 0 bytes, ");
        let to = format!(" to {to} bytes, ");
        let said = |e: &&String| [&from, &to, ": applied"].iter().all(|s| e.contains(*s));
        assert!(
            about.iter().copied().any(|e| said(&e)),
            "{whose}: {about:?}"
        );
    }
}
