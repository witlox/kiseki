//! ADR-028, I-K16: a tenant that keeps a key of its own at a provider, here one that answers as a
//! Vault does. `tests/vault/run.sh` asks a real one.

use std::time::{Duration, Instant};

use cucumber::{given, then, when};
use kiseki_common::ids::OrgId;

use super::cluster_harness::{acquire_own, ClusterHarness};
use super::mtls_certs::{MtlsCerts, TenantClientCert};
use super::multi_node::{cluster, post_to_control_leader};
use super::native_gateway::tenant_https;
use super::s3_keys::{admin, admin_beside, admin_with, rights_file, OPEN};
use crate::KisekiWorld;

#[allow(dead_code)] // the tests of the server use more of it
#[path = "../../../kiseki-server/src/own_keys/fake_vault.rs"]
mod fake_vault;
use fake_vault::FakeVault;

const PATIENCE: Duration = Duration::from_secs(60);
const NODES: [u64; 3] = [1, 2, 3];
/// More than what is kept inline.
const LEN: usize = 100_000;
const KEY: &str = "ours";
const NEXT: &str = "ours-too";

/// The provider, the tenant whose key is there, and another tenant.
#[derive(Default)]
pub struct OwnKey {
    vault: Option<FakeVault>,
    with: Space,
    without: Space,
}

impl std::fmt::Debug for OwnKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} {:?}", self.with, self.without)
    }
}

/// A tenant and its bucket.
#[derive(Clone, Debug, Default)]
struct Space {
    tenant: uuid::Uuid,
    bucket: String,
}

impl Space {
    fn new() -> Self {
        Self {
            tenant: uuid::Uuid::new_v4(),
            bucket: format!("own-{}", uuid::Uuid::new_v4().simple()),
        }
    }
}

fn vault(w: &KisekiWorld) -> &FakeVault {
    w.own_key.vault.as_ref().expect("a Vault")
}

fn url(w: &KisekiWorld, node: u64, space: &Space, name: &str) -> String {
    let port = cluster(w).node(node).ports.s3_http;
    format!("https://localhost:{port}/{}/{name}", space.bucket)
}

fn content(name: &str) -> Vec<u8> {
    name.bytes().cycle().take(LEN).collect()
}

/// What node `node` answers the tenant: the status, and the body of a success.
async fn asks(w: &KisekiWorld, node: u64, space: &Space, name: &str, put: bool) -> (u16, Vec<u8>) {
    let http = tenant_https(cluster(w), OrgId(space.tenant)).expect("a client");
    let url = url(w, node, space, name);
    let ask = if put {
        http.put(url).body(content(name))
    } else {
        http.get(url)
    };
    let answer = ask.send().await.expect("an answer");
    let status = answer.status().as_u16();
    (status, answer.bytes().await.expect("a body").to_vec())
}

/// Every node takes an object of its own and serves it.
async fn is_served(w: &KisekiWorld, space: &Space, patience: Duration) {
    let deadline = Instant::now() + patience;
    for node in NODES {
        let name = format!("from-{node}-{}", uuid::Uuid::new_v4().simple());
        for put in [true, false] {
            loop {
                let (status, body) = asks(w, node, space, &name, put).await;
                if status == 200 {
                    assert!(put || body == content(&name), "{name} at node-{node}");
                    break;
                }
                let again = matches!(status, 403 | 404 | 503) && Instant::now() < deadline;
                assert!(again, "put={put} at node-{node}: {status}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

/// `kiseki-admin own-key …`, which asks the keyserver too.
fn own_key(
    w: &KisekiWorld,
    who: &TenantClientCert,
    args: &[&str],
) -> Result<serde_json::Value, String> {
    let keyserver = cluster(w).keyserver().addr().to_owned();
    let args = [&["own-key"], args, &["--keyserver", &keyserver]].concat();
    admin_with(w, who, 0, &args)
}

fn admin_of(w: &KisekiWorld, space: &Space) -> TenantClientCert {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    certs.mint_tenant_admin_cert(&space.tenant.to_string())
}

async fn make_namespace(w: &KisekiWorld, space: &Space) {
    let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, space.bucket.as_bytes());
    let create = serde_json::json!({
        "namespace_id": id.to_string(),
        "tenant_id": space.tenant.to_string(),
        "shards": 1,
    });
    post_to_control_leader(w, "admin/topology/namespaces", &create).await;
}

/// Who may do what is sealed with the tenant's keys.
fn open_to_all(w: &KisekiWorld, space: &Space) {
    let open = rights_file(&format!("{OPEN}\n"));
    let path = open.path().to_str().expect("a path");
    let args = ["rights", "set", &space.bucket, path];
    admin(w, &space.tenant.to_string(), 0, &args).expect("rights set");
}

#[given("a 3-node mTLS kiseki cluster of its own that may ask a Vault, and two tenants")]
async fn given_cluster(w: &mut KisekiWorld) {
    let certs = std::sync::Arc::new(MtlsCerts::generate(&NODES));
    let (cert, key) = certs.of_a_server("vault");
    let vault = FakeVault::start(&cert, &key, certs.ca_pem_text(), rustls::DEFAULT_VERSIONS).await;
    vault.state().roles.insert("kiseki".into());
    vault.state().keys.insert(KEY.into(), true);
    let env = [
        ("KISEKI_KMS_HOSTS", vault.host()),
        ("KISEKI_TENANT_KEY_TTL_SECS", "15".to_owned()),
        // What is read comes from the disks.
        ("KISEKI_DECRYPT_CACHE_TTL_MS", "0".to_owned()),
    ];
    let env = env.map(|(name, value)| (name.to_owned(), value)).to_vec();
    let start = || ClusterHarness::start_mtls_with(3, certs, env);
    let arc = acquire_own("own key", start).await;
    w.cluster.cluster_guard = Some(arc.expect("a cluster").lock_owned().await);
    w.own_key = OwnKey {
        vault: Some(vault),
        with: Space::new(),
        without: Space::new(),
    };
}

#[when("a cluster admin marks one tenant as one that brings its own key")]
async fn when_marked(w: &mut KisekiWorld) {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let ops = certs.mint_admin_cert("ops-own-key");
    let tenant = w.own_key.with.tenant.to_string();
    own_key(w, &ops, &["mark", &tenant]).expect("own-key mark");
    for space in [&w.own_key.with, &w.own_key.without] {
        make_namespace(w, space).await;
    }
    open_to_all(w, &w.own_key.without);
}

#[then("nothing can be stored for that tenant yet, and the other tenant is served")]
async fn then_waits(w: &mut KisekiWorld) {
    is_served(w, &w.own_key.without, PATIENCE).await;
    for node in NODES {
        let (status, _) = asks(w, node, &w.own_key.with, "early", true).await;
        assert_eq!(status, 503, "PUT at node-{node}");
    }
}

/// `own-key use`, with what else there is to say. It waits about two minutes, and for what the
/// nodes ask of the Vault, which runs here.
async fn use_key(w: &KisekiWorld, key: &str, more: &[&str]) -> Result<serde_json::Value, String> {
    let who = admin_of(w, &w.own_key.with);
    let ca = cluster(w).mtls_certs().expect("mTLS").ca_path();
    let ca = ca.to_str().expect("a path").to_owned();
    let vault = vault(w).address.clone();
    let keyserver = cluster(w).keyserver().addr().to_owned();
    let args = ["--vault-key", key, "--address", &vault, "--authority", &ca];
    let to = ["--keyserver", &keyserver];
    let args = [&["own-key", "use"][..], &args, more, &to].concat();
    admin_beside(w, &who, 0, &args).await
}

/// What the keyservers and the nodes have of it, as the first node that is asked says.
fn shown(w: &KisekiWorld) -> Vec<serde_json::Value> {
    let shown = own_key(w, &admin_of(w, &w.own_key.with), &["show"]).expect("own-key show");
    shown.as_array().expect("nodes").clone()
}

/// A node that was taken over could say that all is well, so a second one looks.
#[then("the key is not put into force with one node that is named twice")]
async fn then_not_twice(w: &mut KisekiWorld) {
    let port = cluster(w).node(1).ports.grpc_data;
    let twice = format!("localhost:{port},localhost:{port}");
    let refused = use_key(w, KEY, &["--control", &twice])
        .await
        .expect_err("one node was enough");
    assert!(refused.contains("no other node"), "{refused}");
    let nodes = shown(w);
    assert_eq!(nodes[0]["adopted"], serde_json::json!([]), "{nodes:?}");
}

#[when("the tenant's admin puts the key in its Vault into force with kiseki-admin")]
async fn when_used(w: &mut KisekiWorld) {
    let done = use_key(w, KEY, &[]).await.expect("own-key use");
    assert_eq!(done["in_force"], true, "{done}");
    open_to_all(w, &w.own_key.with);
}

#[when("the tenant's admin changes to another key in the Vault, and destroys the first")]
async fn when_changed(w: &mut KisekiWorld) {
    vault(w).state().keys.insert(NEXT.into(), true);
    use_key(w, NEXT, &[]).await.expect("own-key use");
    for node in shown(w) {
        let keys: Vec<_> = node["adopted"]
            .as_array()
            .expect("adopted")
            .iter()
            .collect();
        let keys: Vec<_> = keys.iter().map(|of| of["key"].as_str()).collect();
        assert_eq!(keys, [Some(KEY), Some(NEXT)], "{node}");
    }
    vault(w).state().keys.remove(KEY);
}

/// The nodes hold what the first key opened for 15 s.
#[then("every node reads what was stored before, and stores more")]
async fn then_changed(w: &mut KisekiWorld) {
    tokio::time::sleep(Duration::from_secs(17)).await;
    for node in NODES {
        let (status, body) = asks(w, node, &w.own_key.with, "kept", false).await;
        assert!(
            status == 200 && body == content("kept"),
            "node-{node}: {status}"
        );
    }
    is_served(w, &w.own_key.with, PATIENCE).await;
    for node in shown(w) {
        let failure = &node["last"]["failure"];
        assert!(
            node["last"]["at_ms"].is_u64() && failure.is_null(),
            "{node}"
        );
    }
}

#[then("every node stores and serves that tenant's objects, and says that it opened the key")]
async fn then_served(w: &mut KisekiWorld) {
    is_served(w, &w.own_key.with, PATIENCE).await;
    let (status, _) = asks(w, 1, &w.own_key.with, "kept", true).await;
    assert_eq!(status, 200, "PUT of the object that is looked at later");
    let nodes = shown(w);
    assert_eq!(nodes.len(), 3, "{nodes:?}");
    for node in nodes {
        assert_eq!(node["adopted"].as_array().map(Vec::len), Some(1), "{node}");
        let failure = &node["last"]["failure"];
        assert!(
            node["last"]["at_ms"].is_u64() && failure.is_null(),
            "{node}"
        );
    }
}

#[when("the tenant destroys its key in the Vault")]
async fn when_destroyed(w: &mut KisekiWorld) {
    vault(w).state().keys.clear();
}

/// The nodes hold what the key opened for 15 s, and may have asked a moment ago.
#[then(
    "within 30 seconds no node reads or stores anything of that tenant, and it is never said to be missing"
)]
async fn then_gone(w: &mut KisekiWorld) {
    let deadline = Instant::now() + Duration::from_secs(30);
    for node in NODES {
        for put in [false, true] {
            let name = if put { "late" } else { "kept" };
            loop {
                let (status, _) = asks(w, node, &w.own_key.with, name, put).await;
                if status == 503 {
                    break;
                }
                assert_eq!(status, 200, "put={put} at node-{node}");
                assert!(Instant::now() < deadline, "node-{node} still has the key");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

#[then("the other tenant is still served")]
async fn then_others(w: &mut KisekiWorld) {
    is_served(w, &w.own_key.without, PATIENCE).await;
}

#[when("the Vault takes questions and answers none")]
async fn when_silent(w: &mut KisekiWorld) {
    vault(w).state().is_silent = true;
}

#[then(
    "each request of that tenant ends within 10 seconds, and the other tenant waits for nothing"
)]
async fn then_nobody_hangs(w: &mut KisekiWorld) {
    let theirs = &w.own_key.without;
    let (status, _) = asks(w, 1, theirs, "beside", true).await;
    assert_eq!(status, 200, "PUT for the other tenant");
    // Another node may be five seconds behind (I-CS2).
    for node in NODES {
        let began = Instant::now();
        while asks(w, node, theirs, "beside", false).await.0 != 200 {
            assert!(began.elapsed() < Duration::from_secs(5), "node-{node}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    // What the nodes hold is over in this time, and more than five questions are asked.
    let began = Instant::now();
    let mut failed = [0; 3];
    while began.elapsed() < Duration::from_secs(50) {
        let w = &*w;
        let at = NODES.map(|node| async move {
            let asked = Instant::now();
            let ours = async {
                let (status, _) = asks(w, node, &w.own_key.with, "kept", false).await;
                (status, asked.elapsed())
            };
            let other = async {
                let (status, _) = asks(w, node, theirs, "beside", false).await;
                (status, asked.elapsed())
            };
            let (ours, other) = futures::join!(ours, other);
            assert!(matches!(ours.0, 200 | 503), "node-{node}: {ours:?}");
            assert!(ours.1 < Duration::from_secs(10), "node-{node}: {ours:?}");
            let waits = other.0 != 200 || other.1 > Duration::from_secs(2);
            assert!(!waits, "the other tenant at node-{node}: {other:?}");
            u32::from(ours.0 == 503)
        });
        for (all, now) in failed.iter_mut().zip(futures::future::join_all(at).await) {
            *all += now;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // Five that wait for it, and then the node leaves it alone.
    assert!(
        failed.iter().all(|n| *n > 5),
        "without the Vault: {failed:?}"
    );
}

#[when("the Vault answers every question with an error")]
async fn when_broken(w: &mut KisekiWorld) {
    vault(w).state().is_silent = false;
    vault(w).state().answers = Some((503, "{}".into()));
}

/// Five questions in a row fail, and then there is one in 30 s: see `own_keys` in the server.
#[then("while clients ask every node for 70 seconds, each asks the Vault 8 times at most")]
async fn then_left_alone(w: &mut KisekiWorld) {
    // What the nodes still hold is over first, so that each request needs the Vault.
    then_gone(w).await;
    let (began, _) = (Instant::now(), vault(w).asked(""));
    let mut asked = 0;
    while began.elapsed() < Duration::from_secs(70) {
        for node in NODES {
            let (status, _) = asks(w, node, &w.own_key.with, "kept", false).await;
            assert_eq!(status, 503, "GET at node-{node}");
            asked += 1;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let reached = vault(w).asked("");
    eprintln!("{asked} requests of clients, {reached} questions to the Vault");
    assert!(asked > 300, "only {asked} requests");
    assert!((3..=24).contains(&reached), "{reached} questions");
}

#[when("the Vault answers again")]
async fn when_answers(w: &mut KisekiWorld) {
    vault(w).state().answers = None;
}

#[then("within 60 seconds every node serves that tenant again")]
async fn then_again(w: &mut KisekiWorld) {
    is_served(w, &w.own_key.with, Duration::from_secs(60)).await;
    let (status, body) = asks(w, 2, &w.own_key.with, "kept", false).await;
    assert!(status == 200 && body == content("kept"), "{status}");
}
