//! `I-T6`: the nodes compare their clocks.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use cucumber::{then, when};

use super::cluster_harness::ClusterHarness;
use super::multi_node::scrape_metrics;
use crate::KisekiWorld;

const NODES: [u64; 3] = [1, 2, 3];

fn cluster(w: &KisekiWorld) -> &ClusterHarness {
    w.cluster.cluster_guard.as_ref().expect("a cluster")
}

/// How far node `id` says that each other node's clock is off, in seconds.
async fn seen_by(w: &KisekiWorld, id: u64) -> BTreeMap<u64, f64> {
    let text = scrape_metrics(cluster(w).node(id)).await;
    let of = |line: &str| {
        let rest = line.strip_prefix("kiseki_clock_skew_seconds{peer=\"")?;
        let (peer, skew) = rest.split_once("\"} ")?;
        Some((peer.parse().ok()?, skew.trim().parse().ok()?))
    };
    text.lines().filter_map(of).collect()
}

async fn says_its_own_is_off(w: &KisekiWorld, id: u64) -> bool {
    let text = scrape_metrics(cluster(w).node(id)).await;
    let mut lines = text.lines();
    let line = lines.find_map(|l| l.strip_prefix("kiseki_clock_unsync "));
    line.expect("the node compares its clock").trim() == "1"
}

/// Until `fits` holds for what every node of `who` sees of every other node.
async fn until_seen(
    w: &KisekiWorld,
    secs: u64,
    who: &[u64],
    fits: impl Fn(u64, f64) -> bool + Copy,
) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    for id in who {
        loop {
            let seen = seen_by(w, *id).await;
            if seen.len() == NODES.len() - 1 && seen.iter().all(|(peer, skew)| fits(*peer, *skew)) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "node-{id} sees {seen:?} after {secs} s"
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

pub(super) async fn set_ahead(w: &KisekiWorld, id: u64, secs: u64) {
    let node = cluster(w).node(id);
    let url = node.admin_url(&format!("admin/test/clock-ahead/{}", secs * 1000));
    let answer = node.http.post(&url).send().await.expect("the node answers");
    assert!(answer.status().is_success(), "{}", answer.status());
}

#[then(
    regex = r"^within (\d+) seconds every node shows the clocks of the others within 0.5 seconds$"
)]
async fn then_clocks_agree(w: &mut KisekiWorld, secs: u64) {
    until_seen(w, secs, &NODES, |_, skew| skew <= 0.5).await;
}

#[when(regex = r"^node-(\d)'s clock runs (\d+) seconds ahead$")]
async fn when_clock_ahead(w: &mut KisekiWorld, id: u64, secs: u64) {
    set_ahead(w, id, secs).await;
}

#[when(regex = r"^node-(\d)'s clock is right again$")]
async fn when_clock_right(w: &mut KisekiWorld, id: u64) {
    set_ahead(w, id, 0).await;
}

#[then(regex = r"^within (\d+) seconds node-1 and node-3 show node-2's clock (\d+) seconds off$")]
async fn then_clock_off(w: &mut KisekiWorld, secs: u64, off: u32) {
    let near = |skew: f64, want: f64| (skew - want).abs() <= 0.5;
    let fits = |peer, skew| near(skew, if peer == 2 { f64::from(off) } else { 0.0 });
    until_seen(w, secs, &[1, 3], fits).await;
    until_seen(w, secs, &[2], |_, skew| near(skew, f64::from(off))).await;
}

#[then("only node-2 says that its own clock is off")]
async fn then_only_that_one(w: &mut KisekiWorld) {
    for id in NODES {
        assert_eq!(says_its_own_is_off(w, id).await, id == 2, "node-{id}");
    }
}

#[then("no node says that its own clock is off")]
async fn then_none(w: &mut KisekiWorld) {
    for id in NODES {
        assert!(!says_its_own_is_off(w, id).await, "node-{id}");
    }
}
