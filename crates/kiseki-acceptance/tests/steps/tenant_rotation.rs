//! ADR-003, I-K6: a tenant's key is rotated with `kiseki-admin`, on real servers.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use cucumber::{given, then, when};
use kiseki_common::ids::OrgId;

use super::cluster_harness::{acquire_own, ClusterHarness};
use super::helpers::upload_id_in;
use super::identity::records::told_by;
use super::keyserver_fixture::ROTATION_REASON;
use super::multi_node::cluster;
use super::quotas::{answer, client, url};
use super::s3_keys::{admin, admin_ends};
use crate::KisekiWorld;

const NODES: [u64; 3] = [1, 2, 3];
const PATIENCE: Duration = Duration::from_secs(60);
/// For how long a node goes by the keys it has.
const TTL: u64 = 5;
/// More than what is kept inline, and less.
const LARGE: usize = 100_000;
const SMALL: usize = 300;
/// The least that a part may have, and a last one.
const PARTS: [usize; 2] = [5 << 20, LARGE];
const IN_PARTS: &str = "in-parts";

/// What was stored, by name, and the upload that has begun.
#[derive(Debug, Default)]
pub struct Rotated {
    stored: BTreeMap<String, Vec<u8>>,
    upload: String,
    /// The etag of its first part.
    first_part: String,
    /// The chunk that node 1 stored first.
    chunk: String,
}

/// Other content for each `seed`.
fn content(seed: &str, len: usize) -> Vec<u8> {
    format!("{seed}/").bytes().cycle().take(len).collect()
}

/// The object's id.
async fn put(w: &mut KisekiWorld, node: u64, name: &str, bytes: Vec<u8>) -> String {
    let to = url(w, node, name);
    let etag = sent(client(w).put(to).body(bytes.clone())).await;
    w.rotated.stored.insert(name.to_owned(), bytes);
    etag
}

/// Sends until the node has the bucket and its rights: the etag in the answer.
async fn sent(ask: reqwest::RequestBuilder) -> String {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let got = ask.try_clone().unwrap().send().await.expect("an answer");
        let status = got.status().as_u16();
        if status == 200 {
            let etag = got.headers()["etag"].to_str().expect("an etag");
            return etag.trim_matches('"').to_owned();
        }
        let again = matches!(status, 403 | 404 | 503) && Instant::now() < deadline;
        assert!(again, "{status}: {:?}", got.text().await);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn put_part(w: &KisekiWorld, node: u64, number: usize) -> String {
    let (at, upload) = (url(w, node, IN_PARTS), &w.rotated.upload);
    let to = format!("{at}?partNumber={number}&uploadId={upload}");
    let part = content(&format!("part-{number}"), PARTS[number - 1]);
    sent(client(w).put(to).body(part)).await
}

/// The chunks of an object, each with the epoch of the tenant's key that its secret is under.
async fn sealed(w: &KisekiWorld, id: &str) -> Vec<(String, u64)> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        for node in cluster(w).nodes() {
            let at = node.admin_url(&format!("admin/test/composition/{id}"));
            let got = node.http.get(at).send().await.expect("an answer");
            if !got.status().is_success() {
                continue;
            }
            let row: serde_json::Value = got.json().await.expect("JSON");
            let chunks = row["chunk_ids"].as_array().expect("chunks").iter();
            let epochs = row["tenant_key_epochs"].as_array().expect("epochs").iter();
            assert_eq!(chunks.len(), epochs.len(), "{row}");
            let chunks = chunks.map(|c| c.as_str().expect("an id").to_owned());
            return chunks
                .zip(epochs.map(|e| e.as_u64().expect("an epoch")))
                .collect();
        }
        assert!(Instant::now() < deadline, "no node has object {id}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn epochs(sealed: &[(String, u64)]) -> Vec<u64> {
    sealed.iter().map(|(_, epoch)| *epoch).collect()
}

#[given("a 3-node mTLS kiseki cluster whose nodes ask for tenant keys every 5 seconds")]
async fn given_cluster(w: &mut KisekiWorld) {
    let env = [
        ("KISEKI_TENANT_KEY_TTL_SECS", TTL.to_string()),
        // What is read comes from the disks.
        ("KISEKI_DECRYPT_CACHE_TTL_MS", "0".to_owned()),
    ];
    let env = env.map(|(name, value)| (name.to_owned(), value)).to_vec();
    let certs = std::sync::Arc::new(super::mtls_certs::MtlsCerts::generate(&NODES));
    let start = || ClusterHarness::start_mtls_with(3, certs, env);
    let arc = acquire_own("tenant rotation", start).await;
    let guard = arc.expect("a cluster").lock_owned().await;
    let addrs = guard.nodes().map(|n| n.ports.grpc_data);
    let addrs: Vec<_> = addrs.map(|port| format!("127.0.0.1:{port}")).collect();
    guard.keyserver().ask_nodes(&addrs).await.expect("restart");
    w.cluster.cluster_guard = Some(guard);
}

#[given("every node has stored objects for it, and an upload in parts has begun")]
async fn given_stored(w: &mut KisekiWorld) {
    for node in NODES {
        let name = format!("before-{node}");
        let id = put(w, node, &name, content(&name, LARGE)).await;
        let chunks = sealed(w, &id).await;
        assert_eq!(epochs(&chunks), [1]);
        if node == 1 {
            w.rotated.chunk.clone_from(&chunks[0].0);
        }
        let name = format!("small-before-{node}");
        put(w, node, &name, content(&name, SMALL)).await;
    }
    let at = url(w, 1, IN_PARTS);
    let (status, text) = answer(|| client(w).post(format!("{at}?uploads"))).await;
    assert_eq!(status, 200, "{text}");
    w.rotated.upload = upload_id_in(&text);
    w.rotated.first_part = put_part(w, 1, 1).await;
}

#[when("the tenant's admin, and nobody else's, rotates the tenant's key with kiseki-admin")]
async fn when_rotated(w: &mut KisekiWorld) {
    let (keyserver, tenant) = (cluster(w).keyserver(), OrgId(w.bounded.tenant));
    let other = OrgId(uuid::Uuid::new_v4());
    for (by, why) in [
        (Some(other), "of another tenant's admin"),
        (None, "needs the tenant admin's certificate"),
    ] {
        let refused = keyserver.rotate_tenant_key(tenant, by);
        let refused = refused.expect_err("rotated by somebody else");
        assert!(refused.contains(why), "{refused}");
    }
    assert_eq!(keyserver.tenant_key_epochs(tenant), Ok(vec![1]));
    assert_eq!(keyserver.rotate_tenant_key(tenant, Some(tenant)), Ok(2));
    assert_eq!(keyserver.tenant_key_epochs(tenant), Ok(vec![1, 2]));
}

/// A node may go by the old key for as long as it goes by any.
#[then("once its keys have run out every node stores under the new key")]
async fn then_new_key(w: &mut KisekiWorld) {
    tokio::time::sleep(Duration::from_secs(TTL)).await;
    for node in NODES {
        let name = format!("after-{node}");
        let id = put(w, node, &name, content(&name, LARGE)).await;
        assert_eq!(epochs(&sealed(w, &id).await), [2], "by node-{node}");
        let name = format!("small-after-{node}");
        put(w, node, &name, content(&name, SMALL)).await;
    }
}

/// The name of a chunk comes from the tenant's root, which stays. The secret that opens it is
/// wrapped once for each object.
#[then("content that is stored again is the same chunk, with its secret under the new key")]
async fn then_same_chunk(w: &mut KisekiWorld) {
    let old = content("before-1", LARGE);
    for (node, name) in [(2, "again"), (3, "before-1")] {
        let id = put(w, node, name, old.clone()).await;
        let is = [(w.rotated.chunk.clone(), 2)];
        assert_eq!(sealed(w, &id).await, is, "{name}");
    }
}

#[then("the upload is completed, with a part under each key")]
async fn then_completed(w: &mut KisekiWorld) {
    let second = put_part(w, 1, 2).await;
    let etags = BTreeMap::from([(1, w.rotated.first_part.clone()), (2, second)]);
    let at = format!("{}?uploadId={}", url(w, 1, IN_PARTS), w.rotated.upload);
    let list = super::helpers::part_list(&etags);
    let (status, text) = answer(|| client(w).post(&at).body(list.clone())).await;
    assert_eq!(status, 200, "{text}");
    let etag = text.split_once("<ETag>").expect("an etag").1;
    let id = etag.split_once("</ETag>").expect("its end").0;
    let id = id.replace("&quot;", "").replace('"', "");
    let parts = (1..).zip(PARTS);
    let whole = parts.flat_map(|(n, len)| content(&format!("part-{n}"), len));
    let whole = whole.collect();
    w.rotated.stored.insert(IN_PARTS.to_owned(), whole);
    let epochs = epochs(&sealed(w, &id).await);
    assert_eq!((epochs.first(), epochs.last()), (Some(&1), Some(&2)));
}

#[then("every node reads what was stored before the rotation and after it")]
async fn then_read(w: &mut KisekiWorld) {
    assert_eq!(w.rotated.stored.len(), 14);
    for node in NODES {
        for (name, bytes) in &w.rotated.stored {
            let deadline = Instant::now() + PATIENCE;
            loop {
                let got = client(w).get(url(w, node, name)).send().await;
                let got = got.expect("an answer");
                let status = got.status().as_u16();
                let body = got.bytes().await.expect("a body");
                if status == 200 && body == *bytes {
                    break;
                }
                // It may be behind, and then still have the object that was overwritten.
                let again = matches!(status, 403 | 404 | 503) && Instant::now() < deadline;
                assert!(
                    again,
                    "{name} at node-{node}: {status}, {} bytes",
                    body.len()
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

/// What the tenant's receiver has fetched into `into`, in this call and before.
fn received(w: &KisekiWorld, into: &std::path::Path) -> Vec<(u64, String)> {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let receiver = certs.mint_audit_receiver_cert(&w.bounded.tenant.to_string());
    let path = into.to_str().expect("a path");
    let receive = ["operation-records", "receive", path, "once"];
    let (told, ended) = admin_ends(w, &receiver, 0, &receive);
    assert!(ended.is_ok(), "{told}: {ended:?}");
    let files = std::fs::read_dir(into).expect("a directory");
    let files = files.map(|file| file.expect("a file").path());
    let text = files.map(|file| std::fs::read_to_string(file).expect("text"));
    told_by(&text.collect::<String>()).events
}

/// As a tenant gets its events: with its own receiver, which gets those from before it came too.
#[then("the tenant's own receiver gets the record of the rotation")]
async fn then_recorded(w: &mut KisekiWorld) {
    let tenant = w.bounded.tenant.to_string();
    let pipeline = |to| admin(w, &tenant, 0, &["operation-records", "pipeline", to]);
    pipeline("on").expect("pipeline on");
    let into = tempfile::tempdir().expect("a directory");
    let deadline = Instant::now() + PATIENCE;
    loop {
        let events = received(w, into.path());
        let at = |begins: &str| {
            let what = format!(r#"{begins}: rotate the tenant's key ("{ROTATION_REASON}")"#);
            let mut of = events.iter().filter(|(_, text)| *text == what);
            let first = of.next().map(|(number, _)| *number);
            assert!(of.next().is_none(), "twice: {what}");
            first
        };
        if let (Some(asked), Some(done)) = (at("requested"), at("applied, epoch 2")) {
            assert!(asked < done, "{events:?}");
            break;
        }
        assert!(Instant::now() < deadline, "{events:?}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    pipeline("off").expect("pipeline off");
}

#[when("all nodes start again")]
async fn when_restarted(w: &mut KisekiWorld) {
    let guard = w.cluster.cluster_guard.as_mut().expect("a cluster");
    guard.restart_all().await.expect("restart");
}

#[when("the tenant is shredded at the cluster's keyserver")]
async fn when_shredded(w: &mut KisekiWorld) {
    let tenant = OrgId(w.bounded.tenant);
    let shredded = cluster(w).keyserver().shred_tenant_keys(tenant).await;
    shredded.expect("keys shred");
}

#[then(regex = r"^within (\d+) seconds no node reads anything of it, whichever key it was under$")]
async fn then_nothing(w: &mut KisekiWorld, secs: u64) {
    tokio::time::sleep(Duration::from_secs(secs)).await;
    for node in NODES {
        for (name, bytes) in &w.rotated.stored {
            let got = client(w).get(url(w, node, name)).send().await;
            let got = got.expect("an answer");
            let status = got.status();
            assert!(!status.is_success(), "{name} at node-{node}: {status}");
            let body = got.bytes().await.unwrap_or_default();
            assert!(!body.starts_with(&bytes[..SMALL]), "{name} at node-{node}");
        }
    }
}
