//! `I-A8` on a real cluster: records leave the audit log when they may and not before, and the
//! log says up to when they have (ADR-009 §3–§5).

use super::records::{all_on_record, complete_trail, now_ms, trail, Asked, Load};
use super::*;
use crate::steps::client_mount::OWNER;
use crate::steps::s3_keys::admin_with;
use std::sync::atomic::AtomicU64;

/// So large are the devices of a node, and a thousandth of it is the least that its records
/// may be told to take. Three copies of them are on the three nodes.
const DEVICE: u64 = 32 << 20;
/// Records of one write each: at 16 random bytes and more, they are more than that.
const WRITES: usize = 6_000;
/// The group's leader looks once a minute, at what is older than a minute.
const LOOKED: Duration = Duration::from_secs(150);

/// Sizes of this scenario's own. Those that all scenarios share grow with each that ran before,
/// until so many writes fill the disks.
fn small_size() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(100);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[given("a 3-node mTLS kiseki cluster of its own with small disks")]
async fn given_small_cluster(w: &mut KisekiWorld) {
    let certs = Arc::new(MtlsCerts::generate(&NODES));
    let size = vec![("KISEKI_CHUNK_DEVICE_BYTES".to_owned(), DEVICE.to_string())];
    let start = crate::steps::cluster_harness::ClusterHarness::start_mtls_with;
    let cluster = start(3, certs, size).await.expect("a cluster");
    let cluster = Arc::new(tokio::sync::Mutex::new(cluster));
    w.cluster.cluster_guard = Some(cluster.lock_owned().await);
}

#[when(regex = r"^a cluster admin limits the records of operations to 0.1 percent of a node$")]
async fn when_limited(w: &mut KisekiWorld) {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let root = certs.mint_admin_cert("root");
    let limits = ["operation-records", "limits", "0.1", "percent"];
    admin_with(w, &root, 0, &limits).expect("set");
}

fn hold(w: &KisekiWorld, on: &str) -> serde_json::Value {
    let hold = ["operation-records", "hold", on];
    admin(w, &OWNER.to_string(), 0, &hold).expect("an answer")
}

#[when("the tenant's admin holds the tenant's records")]
async fn when_held(w: &mut KisekiWorld) {
    let held = hold(w, "on");
    assert!(held["by_tenant_since"].is_string(), "{held}");
    assert!(held["by_cluster_since"].is_null(), "{held}");
    assert!(held["removed_before"].is_null(), "{held}");
}

#[when("clients store more at every node than there is room for records")]
async fn when_much(w: &mut KisekiWorld) {
    let load = Load::of_sizes(w, small_size);
    let until = Instant::now() + Duration::from_secs(240);
    // Each write that is served is read once.
    while load.served.load(Ordering::Relaxed) < 2 * WRITES {
        assert!(Instant::now() < until, "too slow");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    load.end(w).await;
}

/// The writes: nobody has reads recorded.
fn writes(w: &KisekiWorld) -> Vec<Asked> {
    let asked = w.people.asked.asked.iter();
    asked.filter(|a| a.what.1 == "write").cloned().collect()
}

#[then("none of the tenant's records has left when it is time")]
async fn then_none_left(w: &mut KisekiWorld) {
    // It was looked twice since the last of them was a minute old.
    tokio::time::sleep(Duration::from_secs(185)).await;
    let trail = complete_trail(w, COUNTS).await;
    assert_eq!(trail.removed.len(), 0, "I-A8: {:?}", trail.removed);
    all_on_record(&writes(w), &trail);
}

#[when("the tenant's admin lifts the hold")]
async fn when_lifted(w: &mut KisekiWorld) {
    let held = hold(w, "off");
    assert!(held["by_tenant_since"].is_null(), "{held}");
}

#[then("the oldest records leave at every node, and the audit log says up to when")]
async fn then_oldest_leave(w: &mut KisekiWorld) {
    let until = Instant::now() + LOOKED;
    let trail = loop {
        match trail(w, OWNER) {
            Ok(trail) if trail.removed.len() == NODES.len() => break trail,
            told => {
                let told = told.map(|trail| trail.removed);
                assert!(Instant::now() < until, "nothing left: {told:?}");
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    };
    let (mut gone, mut left) = (0, Vec::new());
    for asked in writes(w) {
        let removed = trail.removed[&asked.node];
        let [sent, over] = asked.ms;
        if over < removed {
            // Every one of them, and nothing says that they were not there.
            assert!(asked.records(&trail).is_empty(), "I-A8: {asked:?}");
            gone += 1;
        } else if sent > removed {
            left.push(asked);
        }
    }
    all_on_record(&left, &trail);
    let left = left.len();
    assert!(gone > 0 && left > 0, "{gone} left the log, {left} did not");
    assert_eq!(trail.gaps, [], "what is removed is no gap");
    let latest = trail.removed.values().max().expect("three");
    assert!(*latest < now_ms() - 60_000, "a new record left: {latest}");
}
