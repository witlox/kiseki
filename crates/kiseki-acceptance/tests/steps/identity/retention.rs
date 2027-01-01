//! `I-A8` on a real cluster: records leave the audit log when they may and not before, and the
//! log says up to when they have (ADR-009 §3–§5).

use super::records::{all_on_record, complete_trail, now_ms, told_by, trail, Asked, Load};
use super::*;
use crate::steps::client_mount::OWNER;
use crate::steps::mtls_certs::{MtlsCerts, TenantClientCert};
use crate::steps::multi_node_admin::tenant_audit_events_on_node;
use crate::steps::s3_keys::{admin_ends, admin_with};
use std::sync::atomic::AtomicU64;

/// So large are the devices of a node, and a thousandth of it is the least that its records
/// may be told to take. Three copies of them are on the three nodes.
const DEVICE: u64 = 32 << 20;
/// Records of one write each: at 16 random bytes and more, they are more than that.
const WRITES: usize = 6_000;
/// The group's leader looks once a minute, at what is older than a minute.
const LOOKED: Duration = Duration::from_secs(150);

/// Sizes of one scenario's own. Those that scenarios share grow with each that runs before or
/// beside it, until so many writes fill the disks, and then the records have no room either.
fn sizes_from(least: u64) -> impl Fn() -> u64 + Clone + Send + 'static {
    let next = Arc::new(AtomicU64::new(least));
    move || next.fetch_add(1, Ordering::Relaxed)
}

#[given("a 3-node mTLS kiseki cluster of its own with small disks")]
async fn given_small_cluster(w: &mut KisekiWorld) {
    // What is removed is off the disks soon, on every node.
    let soon = [
        ("KISEKI_CHUNK_GC_INTERVAL_S", "1"),
        ("KISEKI_CHUNK_RECLAIM_GRACE_S", "2"),
    ];
    let soon = soon.map(|(name, value)| (name.to_owned(), value.to_owned()));
    of_its_own(w, DEVICE, soon.to_vec()).await;
}

/// Such small disks that a tenth of one is full after some thousand records.
#[given("a 3-node mTLS kiseki cluster of its own with tiny disks")]
async fn given_tiny_cluster(w: &mut KisekiWorld) {
    // No node lowers the size up to which the metadata has an object's content. The objects are
    // all smaller, so nothing is on the disks but records.
    let stays = (
        "KISEKI_INLINE_THRESHOLD_RECOMPUTE_S".to_owned(),
        "0".to_owned(),
    );
    of_its_own(w, 1 << 20, vec![stays]).await;
}

async fn of_its_own(w: &mut KisekiWorld, device: u64, mut env: Vec<(String, String)>) {
    let certs = Arc::new(MtlsCerts::generate(&NODES));
    env.push(("KISEKI_CHUNK_DEVICE_BYTES".to_owned(), device.to_string()));
    let start = crate::steps::cluster_harness::ClusterHarness::start_mtls_with;
    let cluster = start(3, certs, env).await.expect("a cluster");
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

/// While there is one, no node frees anything that a hold may cover (ADR-051).
#[when("a cluster admin sets a retention hold on the data of a namespace")]
async fn when_data_held(w: &mut KisekiWorld) {
    use kiseki_proto::v1::{
        set_retention_hold_request::Scope, NamespaceId, SetRetentionHoldRequest,
    };
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let port = cluster(w).node(1).ports.grpc_data;
    let root = certs.mint_admin_cert("root");
    let mut control = crate::steps::multi_node_admin::mtls_control_client(certs, port, &root).await;
    let hold = |on: String| SetRetentionHoldRequest {
        hold_id: "case-7".to_owned(),
        scope: Some(Scope::NamespaceId(NamespaceId { value: on })),
        ttl_seconds: 0,
        reason: "bdd".to_owned(),
    };
    let own = control.set_retention_hold(hold(uuid::Uuid::max().to_string()));
    let refused = own.await.expect_err("that is the audit log's own");
    assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{refused}");
    let held = control.set_retention_hold(hold("trials".to_owned()));
    held.await.expect("a hold");
}

#[when("clients store more at every node than there is room for records")]
async fn when_much(w: &mut KisekiWorld) {
    let load = Load::of_sizes(w, sizes_from(100), Duration::ZERO);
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
    w.people.filled[0] = metric(w, "kiseki_audit_records_device_permille").await;
}

/// That is what tells it later which of them are old enough to leave (ADR-009 §8). Only the group's
/// leader has it.
#[then("the audit log has set the time from which its own events grow old")]
async fn then_marked(w: &mut KisekiWorld) {
    let marked = metric(w, "kiseki_audit_events_marked_timestamp_seconds").await;
    let latest = marked.into_iter().max().unwrap_or(0) * 1000;
    let day = 24 * 60 * 60 * 1000;
    assert!(latest.abs_diff(now_ms()) < day, "I-A8: {marked:?}");
}

#[when("the tenant's admin lifts the hold")]
async fn when_lifted(w: &mut KisekiWorld) {
    let held = hold(w, "off");
    assert!(held["by_tenant_since"].is_null(), "{held}");
}

#[then("the disks get that room back, for no retention hold covers the audit log")]
async fn then_room_back(w: &mut KisekiWorld) {
    let (before, until) = (w.people.filled[0], Instant::now() + LOOKED);
    loop {
        let now = metric(w, "kiseki_audit_records_device_permille").await;
        if now.iter().zip(before).all(|(now, before)| *now < before) {
            return;
        }
        assert!(Instant::now() < until, "I-C2b: {before:?}, now {now:?}");
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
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

fn as_admin(w: &KisekiWorld, words: &[&str]) -> Result<serde_json::Value, String> {
    let words = [&["operation-records"], words].concat();
    admin(w, &OWNER.to_string(), 0, &words)
}

#[when("the tenant's admin turns the pipeline of the records on")]
async fn when_pipeline(w: &mut KisekiWorld) {
    let now = as_admin(w, &["pipeline", "on"]).expect("on");
    assert!(
        now["on"] == true && now["last_confirmed"].is_null(),
        "{now}"
    );
}

/// Whose key is destroyed in the scenario below. No other uses it.
const GONE: uuid::Uuid = uuid::Uuid::from_u128(0x90e);

fn pipeline_of_gone(
    w: &KisekiWorld,
    who: &TenantClientCert,
    words: &[&str],
) -> Result<serde_json::Value, String> {
    let words = [&["operation-records", "pipeline"], words].concat();
    admin_with(w, who, 0, &words)
}

#[when("the admin of a tenant without data turns the pipeline of its records on")]
async fn when_pipeline_of_another(w: &mut KisekiWorld) {
    let own = mtls(w).mint_tenant_admin_cert(&GONE.to_string());
    let now = pipeline_of_gone(w, &own, &["on"]).expect("on");
    assert_eq!(now["on"], true, "{now}");
}

#[then("no cluster admin turns that pipeline off")]
async fn then_not_by_the_cluster(w: &mut KisekiWorld) {
    let op = mtls(w).mint_admin_cert("ops-records");
    let refused = pipeline_of_gone(w, &op, &["off", &GONE.to_string()]);
    let refused = refused.expect_err("it is the tenant's");
    assert!(refused.contains("whose key is destroyed"), "{refused}");
}

#[when("that tenant's keys are shredded at the cluster's keyserver")]
async fn when_gone(w: &mut KisekiWorld) {
    crate::steps::client_mount::shred(w, GONE).await;
}

#[then("a cluster admin turns the pipeline off, and the tenant's trail says who")]
async fn then_by_the_cluster(w: &mut KisekiWorld) {
    let gone = GONE.to_string();
    let op = mtls(w).mint_admin_cert("ops-records");
    // A node asks the keyservers once a second at most, and refused a moment ago.
    let until = Instant::now() + Duration::from_secs(10);
    let now = loop {
        match pipeline_of_gone(w, &op, &["off", &gone]) {
            Ok(now) => break now,
            Err(why) => assert!(Instant::now() < until, "off: {why}"),
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    assert_eq!(now["on"], false, "{now}");
    let off = |e: &serde_json::Value| {
        e["description"] == "SetRecordPipeline, off: applied" && e["actor"] == "CN=ops-records"
    };
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let trail = tenant_audit_events_on_node(cluster(w).node(1), &gone).await;
        if trail.iter().any(off) {
            break;
        }
        assert!(Instant::now() < until, "{trail:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn mtls(w: &KisekiWorld) -> &MtlsCerts {
    cluster(w).mtls_certs().expect("an mTLS cluster")
}

/// Twice, as one that is asked every minute: the second time only what is new. It has its own certificate.
#[when("the tenant's receiver fetches what there is")]
async fn when_received(w: &mut KisekiWorld) {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let receiver = certs.mint_audit_receiver_cert(&OWNER.to_string());
    let into = tempfile::tempdir().expect("a directory");
    let path = into.path().to_str().expect("a path");
    for node in [0, 1] {
        let receive = ["operation-records", "receive", path, "once"];
        let (told, ended) = admin_ends(w, &receiver, node, &receive);
        assert!(ended.is_ok(), "{told}: {ended:?}");
        for file in std::fs::read_dir(into.path()).expect("a directory") {
            let file = file.expect("a file").path();
            assert!(file.extension().is_some_and(|e| e == "jsonl"), "{file:?}");
            w.people.received += &std::fs::read_to_string(&file).expect("text");
            std::fs::remove_file(file).expect("a file");
        }
    }
    let now = as_admin(w, &["pipeline", "show"]).expect("an answer");
    let by = format!("tenant {OWNER} audit receiver CN=collector");
    assert!(
        now["last_confirmed"].is_string() && now["by"] == by,
        "{now}"
    );
    let refused = admin_with(w, &receiver, 0, &["operation-records", "pipeline", "off"]);
    let refused = refused.expect_err("the receiver turned it off");
    assert!(refused.contains("OU=tenant-admin"), "{refused}");
}

/// The first of them is older than the pipeline, or is that it was turned on.
#[then("the receiver has the tenant's own events too, once")]
async fn then_events(w: &mut KisekiWorld) {
    let events = told_by(&w.people.received).events;
    let turned = |(_, text): &&(u64, String)| text == "SetRecordPipeline, on: applied";
    assert_eq!(events.iter().filter(turned).count(), 1, "{events:?}");
    let numbers = events.iter().map(|(number, _)| *number);
    assert!(numbers.eq(1..=events.len() as u64), "{events:?}");
}

/// Also of those that the audit log does not have any more.
#[then("the receiver has a record of every write, once")]
async fn then_received(w: &mut KisekiWorld) {
    let trail = told_by(&w.people.received);
    all_on_record(&writes(w), &trail);
    let which = |r: &serde_json::Value| (r["node"].as_u64(), r["sequence"].as_u64());
    let all: std::collections::BTreeSet<_> = trail.records.iter().map(which).collect();
    assert_eq!(all.len(), trail.records.len(), "some came twice");
}

/// For the scenario with the tiny disks: they have no room for objects.
fn tiny_sizes() -> impl Fn() -> u64 + Clone + Send + 'static {
    let next = sizes_from(20);
    move || {
        let size = next();
        assert!(size <= 4096, "larger ones take the room on the disks");
        size
    }
}

/// What each node says of itself.
async fn metric(w: &KisekiWorld, name: &str) -> [u64; 3] {
    let mut said = [0; 3];
    for (node, said) in NODES.into_iter().zip(&mut said) {
        let node = cluster(w).node(node);
        let told = node.http.get(node.admin_url("metrics")).send().await;
        let told = told.expect("an answer").text().await.expect("text");
        assert!(told.contains(name), "{name} is not there");
        *said = crate::steps::gateway::metric_value(&told, name);
    }
    said
}

/// Nobody deletes what the tenant's admin holds. So the tenant gets no place any more, or nobody
/// does, whichever comes first.
#[when("clients store and read at every node, also when there is no room for more records")]
async fn when_no_room(w: &mut KisekiWorld) {
    let load = Load::of_sizes(w, tiny_sizes(), Duration::from_millis(500));
    let until = Instant::now() + LOOKED;
    loop {
        let one = metric(w, "kiseki_audit_records_tenants_without_room").await;
        let all = metric(w, "kiseki_audit_records_no_room").await;
        if one.iter().zip(all).all(|(one, all)| one + all > 0) {
            break;
        }
        let filled = metric(w, "kiseki_audit_records_device_permille").await;
        let served = load.served.load(Ordering::Relaxed);
        assert!(
            Instant::now() < until,
            "I-A8: still room after {served} requests: {filled:?}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    w.people.full_ms = Some(now_ms());
    // A node measures every half minute, and hears every ten seconds who has no place.
    for later in 0..2 {
        let until = Instant::now() + Duration::from_secs(45);
        while Instant::now() < until {
            load.for_a_while().await;
        }
        w.people.filled[later] = metric(w, "kiseki_audit_records_device_permille").await;
    }
    load.end(w).await;
}

/// What comes in between two measurements is next to nothing on a real disk. Here it is a dozen
/// blocks of the 250 that one has.
#[then("the records take no more room once they have a tenth of a disk")]
async fn then_a_tenth(w: &mut KisekiWorld) {
    let [first, last] = w.people.filled;
    assert!(first.iter().all(|part| *part >= 40), "{first:?}");
    assert!(first.iter().all(|part| *part <= 170), "I-A8: {first:?}");
    // Segments that are merged are there twice for a while.
    let grown = last
        .iter()
        .zip(first)
        .any(|(last, first)| *last > first + 16);
    assert!(!grown, "I-A8: from {first:?} to {last:?}");
}

#[then("clients went on, and every write is on record or in a time of which the audit log says that records are missing")]
async fn then_gap(w: &mut KisekiWorld) {
    let trail = complete_trail(w, COUNTS).await;
    let (writes, full) = (writes(w), w.people.full_ms.expect("a time"));
    all_on_record(&writes, &trail);
    // It is not that everything is a gap.
    let before = writes.iter().filter(|a| !a.may_be_missing(&trail)).count();
    assert!(before > 500, "{before} of {}", writes.len());
    let later: Vec<_> = writes.iter().filter(|a| a.ms[0] > full + 1_000).collect();
    let refused: Vec<_> = later.iter().filter(|a| !a.was_served()).collect();
    // A leader may change meanwhile, on a slow machine.
    let few = refused.len() * 20 <= later.len();
    assert!(
        few,
        "{} of {}: {:?}",
        refused.len(),
        later.len(),
        refused[0]
    );
    let later = later.into_iter();
    let (on_record, missing): (Vec<_>, Vec<_>) = later.partition(|a| !a.records(&trail).is_empty());
    assert!(
        missing.len() > on_record.len(),
        "I-A8: {} left a record",
        on_record.len()
    );
    assert_eq!(trail.removed.len(), 0, "I-A8: {:?}", trail.removed);
}
