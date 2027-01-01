//! `I-NG6c`, ADR-042 §10.1: clients that decrypt what they read, with `kiseki-client get`,
//! `kiseki-admin` and real servers.

use std::process::Command;
use std::time::{Duration, Instant};

use cucumber::{given, then, when};

use super::client_mount::certificate;
use super::helpers::upload_id_in;
use super::identity::records::trail;
use super::multi_node::cluster;
use super::multi_node_admin::{find_kiseki_client, tenant_audit_events};
use super::quotas::{answer, client, url};
use super::s3_keys::{admin, admin_with, rights_file, OPEN};
use crate::KisekiWorld;

const PATIENCE: Duration = Duration::from_secs(60);
pub(super) const NODES: [u64; 3] = [1, 2, 3];
pub(super) const NAME: &str = "in/parts";
const WITHOUT: &str = "clients get no keys in this bucket";

/// Two parts, of which each is a chunk, and a last one that is kept inline.
pub(super) fn parts() -> [Vec<u8>; 3] {
    [5_300_000, 5_250_000, 700].map(|len: u32| {
        let byte = |n: u32| u8::try_from((n ^ (n >> 7) ^ len) % 251).unwrap();
        (0..len).map(byte).collect()
    })
}

/// `kiseki-client get`, from `node`: what it put into the file, or why it failed.
fn get(w: &KisekiWorld, node: u64, options: &[&str]) -> Result<Vec<u8>, String> {
    let (dir, [ca, cert, key]) = certificate(w, w.bounded.tenant);
    let file = dir.path().join("object");
    let port = cluster(w).node(node).ports.native_tcp;
    let out = Command::new(find_kiseki_client().expect("kiseki-client"))
        .env_clear()
        .args(["get", &format!("{}/{NAME}", w.bounded.bucket)])
        .arg(&file)
        .args(["--endpoint", &format!("kiseki://localhost:{port}")])
        .args(["--ca", &ca, "--cert", &cert, "--key", &key])
        .args(options)
        .output()
        .expect("run kiseki-client");
    if out.status.success() {
        return Ok(std::fs::read(&file).expect("the file"));
    }
    let left = std::fs::read_dir(dir.path()).expect("the directory");
    assert_eq!(left.count(), 2, "only the certificate and its key");
    Err(String::from_utf8_lossy(&out.stderr).into_owned())
}

/// Until `node` answers as `is` says.
pub(super) async fn until(
    w: &KisekiWorld,
    node: u64,
    options: &[&str],
    is: impl Fn(&Result<Vec<u8>, String>) -> bool,
) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let got = get(w, node, options);
        if is(&got) {
            return;
        }
        let got = got.map(|content| content.len());
        assert!(Instant::now() < deadline, "node-{node}: {got:?}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

pub(super) fn is_whole(got: &Result<Vec<u8>, String>) -> bool {
    got.as_ref()
        .is_ok_and(|content| *content == parts().concat())
}

fn is_without(got: &Result<Vec<u8>, String>) -> bool {
    got.as_ref().is_err_and(|why| why.contains(WITHOUT))
}

fn as_cluster_admin(w: &KisekiWorld, args: &[&str]) -> Result<serde_json::Value, String> {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    admin_with(w, &certs.mint_admin_cert("ops-client-keys"), 1, args)
}

#[given("an object in it that was uploaded in parts")]
async fn given_object(w: &mut KisekiWorld) {
    let to = url(w, 1, NAME);
    let (status, text) = answer(|| client(w).post(format!("{to}?uploads"))).await;
    assert_eq!(status, 200, "{text}");
    let upload = upload_id_in(&text);
    for (number, part) in (1..).zip(parts()) {
        let to = format!("{to}?partNumber={number}&uploadId={upload}");
        let (status, text) = answer(|| client(w).put(&to).body(part.clone())).await;
        assert_eq!(status, 200, "{text}");
    }
    let to = format!("{to}?uploadId={upload}");
    let (status, text) = answer(|| client(w).post(&to)).await;
    assert_eq!(status, 200, "{text}");
}

#[then("every node gives its content, and no node gives a client its keys")]
#[then("no node gives a client its keys any more, and every node still gives the content")]
async fn then_without(w: &mut KisekiWorld) {
    for node in NODES {
        until(w, node, &[], is_whole).await;
        until(w, node, &["--decrypt-here"], is_without).await;
    }
}

#[when("a cluster admin turns keys for clients on before the tenant's admin has accepted it, that is refused")]
async fn when_too_early(w: &mut KisekiWorld) {
    let bucket = w.bounded.bucket.clone();
    let why = as_cluster_admin(w, &["client-keys", "on", &bucket]).expect_err("turned on");
    assert!(why.contains("crypto_shred_policy_required"), "{why}");
    let tenant = w.bounded.tenant.to_string();
    // Nor does the one do what is the other's.
    let why = admin(w, &tenant, 0, &["client-keys", "on", &bucket]).expect_err("turned on");
    assert!(
        why.contains("PermissionDenied") || why.contains("permission"),
        "{why}"
    );
    let why = as_cluster_admin(w, &["client-keys", "accept", &bucket]).expect_err("accepted");
    assert!(
        why.contains("PermissionDenied") || why.contains("permission"),
        "{why}"
    );
    let shown = admin(w, &tenant, 2, &["client-keys", "show", &bucket]).expect("shown");
    assert_eq!(
        (&shown["accepted"], &shown["on"]),
        (&false.into(), &false.into())
    );
}

#[when("the tenant's admin accepts it, and the cluster admin turns it on")]
async fn when_allowed(w: &mut KisekiWorld) {
    allow(w);
}

pub(super) fn allow(w: &KisekiWorld) {
    let (tenant, bucket) = (w.bounded.tenant.to_string(), w.bounded.bucket.clone());
    admin(w, &tenant, 0, &["client-keys", "accept", &bucket]).expect("accepted");
    as_cluster_admin(w, &["client-keys", "on", &bucket]).expect("turned on");
    let shown = admin(w, &tenant, 2, &["client-keys", "show", &bucket]).expect("shown");
    assert_eq!(shown["in_force"], true, "{shown}");
}

#[then("a client decrypts the object itself, from every node")]
async fn then_opened(w: &mut KisekiWorld) {
    for node in NODES {
        until(w, node, &["--decrypt-here"], is_whole).await;
    }
}

/// With the same certificate, but no right.
#[then("one that may not read it gets nothing from any node")]
async fn then_not_for_everyone(w: &mut KisekiWorld) {
    let (tenant, bucket) = (w.bounded.tenant.to_string(), w.bounded.bucket.clone());
    let set = |entries: &str| {
        let there = admin(w, &tenant, 1, &["rights", "show", &bucket]).expect("rights show");
        let change = there["change"].as_str().expect("a change");
        let file = rights_file(&format!("change {change}\n{entries}\n"));
        let path = file.path().to_str().expect("a path");
        admin(w, &tenant, 1, &["rights", "set", &bucket, path]).expect("rights set");
    };
    set("allow group:https://login.example#others read this");
    for node in NODES {
        until(w, node, &["--decrypt-here"], |got| {
            got.as_ref().is_err_and(|why| !why.contains(WITHOUT))
        })
        .await;
    }
    set(OPEN);
    for node in NODES {
        until(w, node, &["--decrypt-here"], is_whole).await;
    }
}

#[when("the tenant's admin takes that back")]
async fn when_withdrawn(w: &mut KisekiWorld) {
    let (tenant, bucket) = (w.bounded.tenant.to_string(), w.bounded.bucket.clone());
    admin(w, &tenant, 1, &["client-keys", "withdraw", &bucket]).expect("withdrawn");
    let shown = as_cluster_admin(w, &["client-keys", "show", &bucket]).expect("shown");
    assert_eq!(
        (&shown["accepted"], &shown["on"]),
        (&false.into(), &false.into())
    );
}

#[then("the tenant's records say who was given keys, and its audit trail who allowed it")]
async fn then_recorded(w: &mut KisekiWorld) {
    let tenant = w.bounded.tenant;
    let whole = parts().concat().len() as u64;
    let deadline = Instant::now() + PATIENCE;
    loop {
        // Until each node has sent what it has, this fails or says less.
        let records = trail(w, tenant)
            .map(|trail| trail.records)
            .unwrap_or_default();
        let given = |node: u64| {
            let mut all = records.iter().filter(|r| r["operation"] == "read-sealed");
            all.any(|r| {
                let principal = r["principal"].as_str().unwrap_or_default();
                r["node"] == node
                    && r["outcome"] == "done"
                    && r["bytes"] == whole
                    && principal.contains(&tenant.to_string())
            })
        };
        if NODES.into_iter().all(given) {
            break;
        }
        assert!(Instant::now() < deadline, "{records:#?}");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let events = tenant_audit_events(cluster(w).node(2), &tenant.to_string()).await;
    let all: Vec<_> = events.iter().map(ToString::to_string).collect();
    let about: Vec<_> = all
        .iter()
        .filter(|e| e.contains("SetCryptoBoundary, "))
        .collect();
    let applied = about.iter().filter(|e| e.contains(": applied")).count();
    assert_eq!(applied, 3, "{about:#?}");
}

#[then("keys for clients cannot be turned on in either of them")]
async fn then_not_with_hipaa(w: &mut KisekiWorld) {
    let made = w.compressing.clone();
    for bucket in [&made.plain, &made.hipaa] {
        let accept = ["client-keys", "accept", bucket];
        let accepted = admin(w, &made.tenant.to_string(), 0, &accept);
        let turned = as_cluster_admin(w, &["client-keys", "on", bucket]);
        for refused in [accepted, turned] {
            let why = refused.expect_err("HIPAA applies");
            assert!(why.contains("HIPAA applies to the tenant"), "{why}");
        }
    }
}
