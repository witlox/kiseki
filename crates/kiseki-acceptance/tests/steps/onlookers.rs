//! I-O7, ADR-018: who can look at the keys in a server's memory, on real servers.

use std::os::unix::fs::MetadataExt as _;

use cucumber::{given, then};

use super::cluster_harness::{acquire_own, ClusterHarness};
use super::mtls_certs::MtlsCerts;
use super::multi_node::cluster;
use super::multi_node_admin::audit_events_on_node_once;
use crate::KisekiWorld;

const SAID: &str = "storage node 2: the process was started with a library from outside \
                    (LD_PRELOAD, LD_AUDIT or /etc/ld.so.preload) (I-O7)";

#[given("a 3-node kiseki cluster whose second node was started with a library from outside")]
async fn given_preloaded(w: &mut KisekiWorld) {
    let started = acquire_own("3-node LD_PRELOAD", || {
        // With certificates: without them it runs under `dev`, where a debugger is welcome.
        let certs = std::sync::Arc::new(MtlsCerts::generate(&[1, 2, 3]));
        // Every program has this one already, so it changes nothing.
        let library = ("LD_PRELOAD@2".to_owned(), "libc.so.6".to_owned());
        ClusterHarness::start_mtls_with(3, certs, vec![library])
    });
    let cluster = started.await.expect("a cluster");
    w.cluster.cluster_guard = Some(cluster.lock_owned().await);
}

#[then("no other program of their user can read the memory of the servers")]
async fn then_shut_out(w: &mut KisekiWorld) {
    let me = std::fs::metadata("/proc/self").expect("/proc").uid();
    assert_ne!(me, 0, "root may read every process: run this as a user");
    for id in 1..=3 {
        let server = cluster(w).node(id).process.id();
        let memory = std::fs::File::open(format!("/proc/{server}/mem"));
        let refused = memory.expect_err("its keys are in there");
        assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied);
    }
}

#[then("the cluster's audit log says once that the second node runs a library from outside")]
async fn then_audited(w: &mut KisekiWorld) {
    for id in 1..=3 {
        let said = |events: &[serde_json::Value]| -> Vec<serde_json::Value> {
            let of_it = events.iter().filter(|e| {
                let text = e["description"].as_str().unwrap_or_default();
                text.contains("(I-O7)")
            });
            of_it.cloned().collect()
        };
        let node = cluster(w).node(id);
        let events = audit_events_on_node_once(node, |all| !said(all).is_empty()).await;
        let said = said(&events);
        assert_eq!(said.len(), 1, "node {id}: {said:?}");
        assert_eq!(said[0]["description"], SAID, "node {id}");
    }
}

#[then("only the second node's metrics show it")]
async fn then_measured(w: &mut KisekiWorld) {
    for id in 1..=3 {
        let node = cluster(w).node(id);
        let told = node.http.get(node.admin_url("metrics")).send().await;
        let text = told.expect("metrics").text().await.expect("text");
        let shown = |sign: &str| {
            let name = format!("kiseki_memory_exposed{{sign=\"{sign}\"}} ");
            let line = text.lines().find_map(|l| l.strip_prefix(&name));
            line.unwrap_or_else(|| panic!("node {id}: no {name}"))
                .to_owned()
        };
        assert_eq!(shown("preloaded"), if id == 2 { "1" } else { "0" });
        for sign in ["debugger", "core_dumps", "readable", "blind"] {
            assert_eq!(shown(sign), "0", "node {id}: {sign}");
        }
    }
}
