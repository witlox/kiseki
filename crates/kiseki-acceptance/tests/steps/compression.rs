//! I-K14, ADR-044: a tenant's admin has the tenant's data compressed, with `kiseki-admin` and real
//! servers.

use std::time::{Duration, Instant};

use cucumber::{given, then, when};
use kiseki_common::ids::OrgId;
use kiseki_proto::v1 as pb;

use super::multi_node::{cluster, composition_chunks_any_node, inspect_chunk};
use super::multi_node_admin::{mtls_control_client, tenant_audit_events};
use super::native_gateway::tenant_https;
use super::s3_keys::{admin, rights_file, OPEN};
use crate::KisekiWorld;

const PATIENCE: Duration = Duration::from_secs(60);
pub(super) const LEN: u64 = 300_000;

/// A tenant with two buckets, and what it has stored in them.
#[derive(Clone, Debug, Default)]
pub struct Compressing {
    pub(super) tenant: uuid::Uuid,
    pub(super) plain: String,
    pub(super) hipaa: String,
    /// Bucket and name.
    pub(super) stored: Vec<(String, String)>,
}

/// Like no other, and more than what is kept inline.
fn content(name: &str) -> Vec<u8> {
    let line = format!("{name}: one line of a log, much like the next\n");
    let long = line.into_bytes().into_iter().cycle();
    long.take(LEN.try_into().unwrap()).collect()
}

fn client(w: &KisekiWorld) -> reqwest::Client {
    tenant_https(cluster(w), OrgId(w.compressing.tenant)).expect("a client")
}

fn url(w: &KisekiWorld, node: u64, bucket: &str, name: &str) -> String {
    let port = cluster(w).node(node).ports.s3_http;
    format!("https://localhost:{port}/{bucket}/{name}")
}

/// Stores a new object, and says how many bytes of it are stored on `node`, which has a copy of
/// every chunk.
pub(super) async fn stored(w: &mut KisekiWorld, node: u64, bucket: &str) -> u64 {
    let name = uuid::Uuid::new_v4().simple().to_string();
    let deadline = Instant::now() + PATIENCE;
    let id = loop {
        let put = client(w)
            .put(url(w, node, bucket, &name))
            .body(content(&name));
        let put = put.send().await.expect("an answer");
        let status = put.status().as_u16();
        if status == 200 {
            let id = put.headers()["etag"].to_str().unwrap();
            break id.trim_matches('"').to_owned();
        }
        // The node may not have the bucket or its rights yet.
        let again = matches!(status, 403 | 404 | 503) && Instant::now() < deadline;
        assert!(again, "PUT to {bucket}: {status}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let chunks = composition_chunks_any_node(cluster(w), &id).await;
    assert!(!chunks.is_empty(), "{name} has no chunks");
    let mut all = 0;
    for chunk in chunks {
        let said = inspect_chunk(cluster(w).node(node), &chunk).await;
        let has = said["fragment0_bytes"].as_u64();
        all += has.unwrap_or_else(|| panic!("node-{node} has none of {chunk}: {said}"));
    }
    w.compressing.stored.push((bucket.to_owned(), name));
    all
}

#[given("a tenant with two buckets, one of them tagged HIPAA")]
async fn given_buckets(w: &mut KisekiWorld) {
    let tenant = uuid::Uuid::new_v4();
    let named = |what| format!("{what}-{}", uuid::Uuid::new_v4().simple());
    let made = Compressing {
        tenant,
        plain: named("plain"),
        hipaa: named("hipaa"),
        stored: Vec::new(),
    };
    for (bucket, tags) in [(&made.plain, vec![]), (&made.hipaa, vec!["hipaa"])] {
        let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, bucket.as_bytes());
        let create = serde_json::json!({
            "namespace_id": id.to_string(),
            "tenant_id": tenant.to_string(),
            "shards": 1,
            "compliance_tags": tags,
        });
        super::multi_node::post_to_control_leader(w, "admin/topology/namespaces", &create).await;
        let open = rights_file(&format!("{OPEN}\n"));
        let path = open.path().to_str().expect("a path");
        let set = ["rights", "set", bucket, path];
        admin(w, &tenant.to_string(), 0, &set).expect("rights set");
    }
    w.compressing = made;
}

#[given("it stores an object in each, which takes as much space as it is long")]
async fn given_stored(w: &mut KisekiWorld) {
    let made = w.compressing.clone();
    for bucket in [&made.plain, &made.hipaa] {
        for node in 1..=3 {
            assert_eq!(
                stored(w, node, bucket).await,
                LEN,
                "{bucket} on node-{node}"
            );
        }
    }
}

#[when("its admin turns compression on with kiseki-admin")]
async fn when_on(w: &mut KisekiWorld) {
    let tenant = w.compressing.tenant.to_string();
    let show = || admin(w, &tenant, 1, &["compression", "show"]).expect("compression show");
    assert_eq!(show()["on"], false);
    admin(w, &tenant, 1, &["compression", "on"]).expect("compression on");
    assert_eq!(show()["on"], true);
}

#[then("a new object takes less than a tenth of that in the bucket without the tag, whichever node stores it")]
async fn then_less(w: &mut KisekiWorld) {
    let bucket = w.compressing.plain.clone();
    let deadline = Instant::now() + PATIENCE;
    for node in 1..=3 {
        loop {
            let takes = stored(w, node, &bucket).await;
            if takes < LEN / 10 {
                break;
            }
            // The node applies the setting a moment after the leader.
            assert_eq!(takes, LEN);
            assert!(Instant::now() < deadline, "node-{node} compresses nothing");
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

/// Each node has the setting by now: the step before has seen it.
#[then("still as much in the bucket with the tag")]
async fn then_as_much(w: &mut KisekiWorld) {
    let bucket = w.compressing.hipaa.clone();
    for node in 1..=3 {
        assert_eq!(stored(w, node, &bucket).await, LEN, "on node-{node}");
    }
}

#[then("every node gives back all that was stored, before and after")]
async fn then_same(w: &mut KisekiWorld) {
    let all = w.compressing.stored.clone();
    assert!(all.len() >= 12, "{all:?}");
    let deadline = Instant::now() + PATIENCE;
    for node in 1..=3 {
        for (bucket, name) in &all {
            loop {
                let get = client(w).get(url(w, node, bucket, name)).send().await;
                let get = get.expect("an answer");
                let status = get.status().as_u16();
                if status == 200 {
                    let read = get.bytes().await.expect("the content");
                    assert!(read[..] == content(name)[..], "{name} from node-{node}");
                    break;
                }
                let again = matches!(status, 404 | 503) && Instant::now() < deadline;
                assert!(again, "GET {name} from node-{node}: {status}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

#[then("the tenant's audit trail says that it was turned on")]
async fn then_recorded(w: &mut KisekiWorld) {
    let tenant = w.compressing.tenant.to_string();
    let events = tenant_audit_events(cluster(w).node(2), &tenant).await;
    let all = events.iter().map(ToString::to_string);
    let about: Vec<_> = all.filter(|e| e.contains("SetCompression, ")).collect();
    let applied = about
        .iter()
        .any(|e| e.contains("SetCompression, on: applied"));
    assert!(applied, "{about:?}");
}

#[then("the admin of a tenant that is tagged HIPAA itself cannot turn it on")]
async fn then_not_with_hipaa(w: &mut KisekiWorld) {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let ops = certs.mint_admin_cert("ops-compression");
    let deadline = Instant::now() + PATIENCE;
    let mut asked = (1..=3).cycle();
    // Only the leader of the control plane keeps tags.
    let tenant = loop {
        let port = cluster(w).node(asked.next().unwrap()).ports.grpc_data;
        let create = pb::CreateOrganizationRequest {
            name: "compression-hipaa".into(),
            compliance_tags: vec![pb::ComplianceTag::Hipaa.into()],
            ..Default::default()
        };
        let mut ops = mtls_control_client(certs, port, &ops).await;
        match ops.create_organization(create).await {
            Ok(made) => break made.into_inner().org_id.expect("an id").value,
            Err(not) => assert!(Instant::now() < deadline, "CreateOrganization: {not}"),
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let refused = admin(w, &tenant, 0, &["compression", "on"]).expect_err("turned on");
    assert!(refused.contains("HIPAA applies to the tenant"), "{refused}");
    let shown = admin(w, &tenant, 0, &["compression", "show"]).expect("compression show");
    assert_eq!(
        (&shown["on"], &shown["hipaa"]),
        (&false.into(), &true.into())
    );
}
