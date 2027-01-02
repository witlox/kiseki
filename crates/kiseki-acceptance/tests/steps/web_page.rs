//! ADR-025 W7: the web page of real servers, as somebody with a certificate gets it.

use std::time::{Duration, Instant};

use cucumber::{given, then, when};

use super::cluster_harness::ClusterHarness;
use super::mtls_certs::TenantClientCert;
use super::multi_node::cluster;
use super::ports::PortReservation;
use super::s3_keys::admin_with;
use crate::KisekiWorld;

const NODES: std::ops::RangeInclusive<u64> = 1..=5;
const PATIENCE: Duration = Duration::from_secs(60);
const PORT: &str = "the port of the web page";
const TENANT: &str = "00000000-0000-0000-0000-000000000042";

/// Trusts the cluster, and shows `id` if it has one.
fn browser(w: &KisekiWorld, id: Option<&TenantClientCert>) -> reqwest::Client {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let ca = reqwest::Certificate::from_pem(certs.ca_pem_text().as_bytes()).expect("the CA");
    let with = reqwest::Client::builder()
        .add_root_certificate(ca)
        // The certificate of a node names it `localhost`; its page is at an address of its own.
        .danger_accept_invalid_hostnames(true)
        .timeout(Duration::from_secs(30));
    let with = match id {
        None => with,
        Some(id) => {
            let pem = format!("{}\n{}", id.cert_pem, id.key_pem);
            with.identity(reqwest::Identity::from_pem(pem.as_bytes()).expect("an identity"))
        }
    };
    with.build().expect("a client")
}

fn page(w: &KisekiWorld, node: u64, path: &str) -> String {
    let port = &w.cluster.name_index_state[PORT];
    format!("https://127.0.0.{node}:{port}{path}")
}

async fn get(from: &reqwest::Client, url: &str) -> (u16, String) {
    let got = from.get(url).send().await;
    let got = got.unwrap_or_else(|e| panic!("{url}: {e:?}"));
    let headers = got.headers();
    if url.contains("/ui") {
        let policy = headers.get("content-security-policy");
        let policy = policy.and_then(|p| p.to_str().ok()).unwrap_or_default();
        assert!(policy.contains("default-src 'none'"), "{url}: {policy}");
    }
    (got.status().as_u16(), got.text().await.expect("a body"))
}

#[given("a 5-node mTLS kiseki cluster of its own with a web page on every node")]
async fn given_pages(w: &mut KisekiWorld) {
    // Each node has an address of its own, so one port is enough.
    let port = PortReservation::allocate().ports().metrics;
    let addr = |node| {
        let name = format!("KISEKI_UI_ADDR@{node}");
        (name, format!("127.0.0.{node}:{port}"))
    };
    let certs = super::mtls_certs::MtlsCerts::generate(&NODES.collect::<Vec<_>>());
    let env = NODES.map(addr).collect();
    let started = ClusterHarness::start_mtls_with(5, std::sync::Arc::new(certs), env).await;
    let started = std::sync::Arc::new(tokio::sync::Mutex::new(started.expect("a cluster")));
    w.cluster.cluster_guard = Some(started.lock_owned().await);
    w.cluster
        .name_index_state
        .insert(PORT.to_owned(), port.to_string());
}

#[then(
    "the certificate of an SRE opens the page and its panels at every node, and no panel for admins"
)]
async fn then_an_sre_sees(w: &mut KisekiWorld) {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let sre = browser(w, Some(&certs.mint_role_cert("sam", "sre-on-call")));
    for node in NODES {
        let (status, shown) = get(&sre, &page(w, node, "/ui")).await;
        assert_eq!(status, 200, "node-{node}: {shown}");
        assert!(shown.contains(&format!("Node {node}")), "{shown}");
        for (panel, has) in [
            ("health", "nodes are well"),
            ("nodes", "Shards that it votes in"),
            ("devices", "Pools"),
            ("shards", "Who votes"),
        ] {
            assert!(shown.contains(&format!("href=\"#{panel}\"")), "{shown}");
            let (status, said) = get(&sre, &page(w, node, &format!("/ui/panel/{panel}"))).await;
            assert!(
                status == 200 && said.contains(has),
                "{panel}: {status} {said}"
            );
            assert!(
                said.contains(&format!("Read from node {node} at")),
                "{said}"
            );
        }
        for panel in ["tenants", "keys", "audit", "holds"] {
            assert!(!shown.contains(&format!("href=\"#{panel}\"")), "{shown}");
            let (status, said) = get(&sre, &page(w, node, &format!("/ui/panel/{panel}"))).await;
            assert_eq!(status, 403, "{panel}: {said}");
        }
    }
}

#[then(
    "a tenant, its admin and a node are refused, and without a certificate there is no connection"
)]
async fn then_others_do_not(w: &mut KisekiWorld) {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let strangers = [
        certs.mint_kiseki_tenant_cert(TENANT),
        certs.mint_tenant_admin_cert(TENANT),
        certs.mint_cert_with_raw_san("node-2", "spiffe://cluster/fabric/127.0.0.2"),
    ];
    for path in ["/ui", "/ui/ui.js", "/ui/panel/health", "/ui/history"] {
        for (who, id) in strangers.iter().enumerate() {
            let (status, said) = get(&browser(w, Some(id)), &page(w, 2, path)).await;
            assert_eq!(status, 403, "{who} {path}: {said}");
        }
        let without = browser(w, None).get(page(w, 2, path)).send().await;
        assert!(without.is_err(), "{path}: {without:?}");
    }
}

#[then("the metrics port of every node has no page, and still has its health and its metrics")]
async fn then_not_on_the_metrics_port(w: &mut KisekiWorld) {
    let plain = reqwest::Client::new();
    for node in NODES {
        let port = cluster(w).node(node).ports.metrics;
        for (path, wanted) in [
            ("/ui", 404),
            ("/ui/panel/health", 404),
            ("/ui/ui.js", 404),
            ("/health", 200),
            ("/metrics", 200),
            ("/admin/nodes", 200),
        ] {
            let (status, _) = get(&plain, &format!("http://127.0.0.1:{port}{path}")).await;
            assert_eq!(status, wanted, "node-{node}: {path}");
        }
    }
}

#[when("a cluster admin drains node-5 with kiseki-admin")]
async fn when_drained(w: &mut KisekiWorld) {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let id = certs.mint_admin_cert("dora");
    admin_with(w, &id, 0, &["drain", "5"]).expect("drains");
}

#[then("the page of every node shows that node-5 drains, or is out")]
async fn then_shown(w: &mut KisekiWorld) {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let admin = browser(w, Some(&certs.mint_admin_cert("dora")));
    // Node 5 itself may have ended by then.
    for node in 1..5 {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let (_, said) = get(&admin, &page(w, node, "/ui/panel/nodes")).await;
            let rows = said.split("<tr>");
            let row = rows.clone().find(|row| row.contains(">Node 5</a>"));
            if let Some(row) = row {
                assert!(
                    row.contains("drains") || row.contains("out for good"),
                    "node-{node}: {row}"
                );
                let others = rows.filter(|row| row.contains(">Node ") && !row.contains("Node 5"));
                for other in others {
                    assert!(!other.contains("drains"), "{other}");
                }
                break;
            }
            // While the control plane changes its voters, a node may not be able to tell.
            assert!(said.contains("not known"), "node-{node}: {said}");
            assert!(Instant::now() < deadline, "node-{node}: {said}");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}
