#![allow(clippy::expect_used)]
//! `I-SF1`, `I-SF2`: the system disks decide how small an object has to be to stay in the log.

use std::time::{Duration, Instant};

use cucumber::{given, then, when};

use super::multi_node::{
    body_of_its_own, chunks_of, holders, put_body_to_leader, scrape_metrics, unique_key,
};
use crate::KisekiWorld;

const SIZES: [usize; 2] = [4096, 100];

#[given("a 3-node kiseki cluster whose system disks are over their hard limit")]
async fn given_full_disks(w: &mut KisekiWorld) {
    let cluster = super::cluster_harness::acquire_cluster_3_full_system_disks().await;
    let guard = cluster.expect("the cluster starts").lock_owned().await;
    assert!(guard.leader_id().await.is_some(), "no elected leader");
    w.cluster.cluster_guard = Some(guard);
    w.cluster.bucket = Some("default".to_owned());
}

#[given(regex = r#"^the leaders say that all shards are at the floor for the reason "(\w+)"$"#)]
async fn given_reason(w: &mut KisekiWorld, reason: String) {
    let cluster = w.cluster.cluster_guard.as_ref().expect("a cluster");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (mut wanted, mut others) = (0, 0);
        for node in cluster.nodes() {
            for line in scrape_metrics(node).await.lines() {
                let of = line.strip_prefix("kiseki_shard_inline_threshold_reason{reason=\"");
                let Some((is, shards)) = of.and_then(|l| l.split_once("\"} ")) else {
                    continue;
                };
                let shards: u64 = shards.trim().parse().expect("a number");
                *(if is == reason {
                    &mut wanted
                } else {
                    &mut others
                }) += shards;
            }
        }
        if wanted > 0 && others == 0 {
            return;
        }
        let so = format!("{wanted} shards for {reason}, {others} for others");
        assert!(Instant::now() < deadline, "{so}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[when("a client writes an object of 4096 bytes and one of 100 bytes")]
async fn when_two_sizes(w: &mut KisekiWorld) {
    write_two(w).await;
}

async fn write_two(w: &mut KisekiWorld) {
    for size in SIZES {
        let etag = put_body_to_leader(w, &unique_key(), &body_of_its_own(size)).await;
        let kept = &mut w.cluster.name_index_state;
        kept.insert(format!("full_disk_{size}"), etag);
    }
}

/// On how many nodes each of the two is a chunk: once it is `wanted`, or after a while.
async fn on_nodes(w: &KisekiWorld, wanted: [usize; 2]) -> [usize; 2] {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut on = [0; 2];
        for (size, on) in SIZES.iter().zip(&mut on) {
            let etag = &w.cluster.name_index_state[&format!("full_disk_{size}")];
            for chunk in chunks_of(w, etag).await {
                *on += holders(w, &chunk).await.len();
            }
        }
        if on == wanted || Instant::now() > deadline {
            return on;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[then("the bytes of the first are chunks on every node, and those of the second on none")]
async fn then_only_the_smallest(w: &mut KisekiWorld) {
    // The leader decides first, and then the log and each gateway hear of it.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let on = on_nodes(w, [3, 0]).await;
        if on == [3, 0] {
            return;
        }
        assert!(Instant::now() < deadline, "{on:?}");
        write_two(w).await;
    }
}

#[then("the bytes of both are chunks on no node")]
async fn then_both_inline(w: &mut KisekiWorld) {
    assert_eq!(on_nodes(w, [0, 0]).await, [0, 0]);
}
