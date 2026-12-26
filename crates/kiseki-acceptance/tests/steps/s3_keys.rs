//! ADR-058: a tenant's admin makes an S3 access key with `kiseki-admin`, and
//! a client that has only the key uses S3 on every node of a TLS cluster.
//!
//! The client is `curl --aws-sigv4`, so that the signature is not our own.

use std::process::{Command, Output};
use std::time::{Duration, Instant};

use cucumber::{then, when};

use super::cluster_harness::ClusterHarness;
use crate::KisekiWorld;

/// An access key, and the tenant whose it is.
#[derive(Clone, Debug)]
pub struct Key {
    tenant: String,
    id: String,
    secret: String,
}

/// What a scenario has made.
#[derive(Debug, Default)]
pub struct S3Keys {
    keys: Vec<Key>,
    bucket: String,
}

const CONTENT: &str = "what the key's tenant stored";

fn cluster(w: &KisekiWorld) -> &ClusterHarness {
    let guard = w.cluster.cluster_guard.as_ref();
    guard.expect("a 3-node mTLS cluster")
}

/// `kiseki-admin access-key <args>` as the admin of `tenant`, asking the nodes
/// from `first` on.
fn access_key(w: &KisekiWorld, tenant: &str, first: usize, args: &[&str]) -> serde_json::Value {
    let cluster = cluster(w);
    let certs = cluster.mtls_certs().expect("an mTLS cluster");
    let admin = certs.mint_tenant_admin_cert(tenant);
    let dir = tempfile::tempdir().expect("a directory");
    let write = |name: &str, pem: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, pem).expect("written");
        path
    };
    let nodes = cluster.running_nodes().map(|n| n.ports.grpc_data);
    let mut nodes: Vec<_> = nodes.map(|port| format!("localhost:{port}")).collect();
    nodes.rotate_left(first);
    let bin = crate::steps::keyserver_fixture::find_admin_binary().expect("kiseki-admin");
    let out = Command::new(bin)
        .env_clear()
        .args(["--json", "access-key"])
        .args(args)
        .args(["--control", &nodes.join(",")])
        .arg("--ca")
        .arg(certs.ca_path())
        .arg("--cert")
        .arg(write("cert.pem", &admin.cert_pem))
        .arg("--key")
        .arg(write("key.pem", &admin.key_pem))
        .output()
        .expect("run kiseki-admin");
    let told = String::from_utf8_lossy(&out.stdout);
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "access-key {}: {why}", args[0]);
    serde_json::from_str(told.trim()).expect("JSON")
}

fn new_key(w: &KisekiWorld, tenant: &str, first: usize) -> Key {
    let made = access_key(w, tenant, first, &["create"]);
    let field = |name: &str| made[name].as_str().expect(name).to_owned();
    Key {
        tenant: tenant.to_owned(),
        id: field("access_key_id"),
        secret: field("secret_access_key"),
    }
}

/// A request to node `node` without a certificate: its status and its body.
/// `CREATE` is a PUT that is to succeed only if nothing is there.
fn curl(
    w: &KisekiWorld,
    node: u64,
    key: Option<(&str, &str)>,
    (method, path, body): (&str, &str, Option<&str>),
) -> (u16, String) {
    let cluster = cluster(w);
    let certs = cluster.mtls_certs().expect("an mTLS cluster");
    let port = cluster.node(node).ports.s3_http;
    let mut curl = Command::new("curl");
    curl.env_clear()
        .args(["--silent", "--show-error", "--max-time", "30"])
        .args(["--write-out", "\n%{http_code}"])
        .args(["--resolve", &format!("localhost:{port}:127.0.0.1")])
        .arg("--cacert")
        .arg(certs.ca_path());
    match method {
        "HEAD" => curl.arg("--head"),
        "CREATE" => curl.args(["--request", "PUT", "--header", "If-None-Match: *"]),
        method => curl.args(["--request", method]),
    };
    if let Some((id, secret)) = key {
        curl.args(["--aws-sigv4", "aws:amz:us-east-1:s3"])
            .args(["--user", &format!("{id}:{secret}")]);
    }
    if let Some(body) = body {
        curl.args(["--data-binary", body]);
    }
    let out: Output = curl
        .arg(format!("https://localhost:{port}{path}"))
        .output()
        .expect("run curl");
    let told = String::from_utf8_lossy(&out.stdout).into_owned();
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "curl {method} {path}: {why}");
    let (body, status) = told.rsplit_once('\n').expect("a status");
    (status.parse().expect("a number"), body.to_owned())
}

/// As [`curl`], until it answers `wanted` or `within` is over. A cluster that
/// has just started, or a node that lags behind, may ask to try again.
async fn curl_until(
    w: &KisekiWorld,
    node: u64,
    key: Option<(&str, &str)>,
    request: (&str, &str, Option<&str>),
    (wanted, within): (u16, Duration),
) -> String {
    let until = Instant::now() + within;
    loop {
        let (status, body) = curl(w, node, key, request);
        if status == wanted {
            return body;
        }
        let (method, path, _) = request;
        assert!(
            Instant::now() < until,
            "node {node}: {method} {path} answers {status} and not {wanted}: {body}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

const NODES: [u64; 3] = [1, 2, 3];
const SOON: Duration = Duration::from_secs(20);

fn parts(key: &Key) -> (&str, &str) {
    (&key.id, &key.secret)
}

/// One key of each, asked for from another node first: at most one of them
/// leads the control plane, so the command has to find it.
#[when("the admins of two tenants make S3 access keys with kiseki-admin")]
async fn when_keys_are_made(w: &mut KisekiWorld) {
    let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let keys = [(a, 0), (b, 1), (a, 2)];
    let keys = keys.map(|(tenant, first)| new_key(w, &tenant.to_string(), first));
    let listed = access_key(w, &keys[0].tenant, 0, &["list"]).to_string();
    assert!(listed.contains(&keys[0].id) && listed.contains(&keys[2].id));
    assert!(!listed.contains(&keys[1].id), "another tenant's key");
    for key in &keys {
        assert!(!listed.contains(&key.secret), "a list has no secrets");
    }
    w.s3_keys.keys = keys.to_vec();
    w.s3_keys.bucket = format!("keys-{}", uuid::Uuid::new_v4().simple());
}

#[then(
    "a client that has only the first tenant's key stores an object and reads it from every node"
)]
async fn then_the_key_works(w: &mut KisekiWorld) {
    let key = &w.s3_keys.keys[0];
    let bucket = format!("/{}", w.s3_keys.bucket);
    let object = format!("{bucket}/k");
    curl_until(w, 1, Some(parts(key)), ("PUT", &bucket, None), (200, SOON)).await;
    let put = ("PUT", object.as_str(), Some(CONTENT));
    curl_until(w, 1, Some(parts(key)), put, (200, SOON)).await;
    // The tenant's other key is as good.
    for (node, key) in NODES.into_iter().zip([0, 2, 0]) {
        let key = parts(&w.s3_keys.keys[key]);
        let read = curl_until(w, node, Some(key), ("GET", &object, None), (200, SOON)).await;
        assert_eq!(read, CONTENT, "from node {node}");
    }
}

/// Conditional writes and deletes wait for the shard's leader. One node leads
/// it, so the others have to forward them.
#[then("every node takes a conditional write and a delete with that key")]
async fn then_every_node_changes(w: &mut KisekiWorld) {
    let key = Some(parts(&w.s3_keys.keys[0]));
    for node in NODES {
        let object = format!("/{}/from-{node}", w.s3_keys.bucket);
        let create = ("CREATE", object.as_str(), Some(CONTENT));
        curl_until(w, node, key, create, (200, SOON)).await;
        let (again, body) = curl(w, node, key, create);
        assert_eq!(again, 412, "node {node}: {body}");
        let get = ("GET", object.as_str(), None);
        let read = curl_until(w, node, key, get, (200, SOON)).await;
        assert_eq!(read, CONTENT, "from node {node}");
        let delete = ("DELETE", object.as_str(), None);
        curl_until(w, node, key, delete, (204, SOON)).await;
        curl_until(w, node, key, get, (404, SOON)).await;
    }
}

#[then("no node serves it without a key, with another secret, or to the other tenant's key")]
async fn then_nobody_else(w: &mut KisekiWorld) {
    let object = format!("/{}/k", w.s3_keys.bucket);
    let get = ("GET", object.as_str(), None);
    let [own, other, _] = &w.s3_keys.keys[..] else {
        panic!("three keys");
    };
    for node in NODES {
        for (key, status, code) in [
            (None, 403, "AccessDenied"),
            (
                Some((own.id.as_str(), other.secret.as_str())),
                403,
                "SignatureDoesNotMatch",
            ),
            (Some(parts(other)), 404, ""),
        ] {
            let (told, body) = curl(w, node, key, get);
            assert_eq!(told, status, "node {node}: {body}");
            assert!(body.contains(code), "node {node}: {body}");
            assert!(!body.contains(CONTENT), "node {node}");
        }
    }
}

#[when("the first tenant's admin revokes that key with kiseki-admin")]
async fn when_revoked(w: &mut KisekiWorld) {
    let key = &w.s3_keys.keys[0];
    access_key(w, &key.tenant, 1, &["revoke", &key.id]);
}

/// ADR-058 D5: within 60 s; at once on a node that hears the leader.
#[then("every node refuses the key within 60 seconds, and still takes the tenant's other one")]
async fn then_refused(w: &mut KisekiWorld) {
    let object = format!("/{}/k", w.s3_keys.bucket);
    let get = ("GET", object.as_str(), None);
    let [revoked, _, other] = &w.s3_keys.keys[..] else {
        panic!("three keys");
    };
    let limit = Duration::from_secs(60);
    for node in NODES {
        let told = curl_until(w, node, Some(parts(revoked)), get, (403, limit)).await;
        assert!(told.contains("InvalidAccessKeyId"), "node {node}: {told}");
        let read = curl_until(w, node, Some(parts(other)), get, (200, SOON)).await;
        assert_eq!(read, CONTENT, "from node {node}");
    }
}
