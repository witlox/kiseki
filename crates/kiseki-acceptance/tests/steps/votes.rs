//! I-SF4, ADR-030 "votes leave slow disks": real servers move votes that nobody asked them to.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cucumber::{given, then, when};

use super::by_itself::{answered, bucket_in, client, limits, ops, shards, url, ByItself};
use super::cluster_harness::{acquire_own, ClusterHarness};
use super::gateway::metric_value;
use super::mtls_certs::MtlsCerts;
use super::multi_node::{cluster, scrape_metrics};
use super::multi_node_admin::audit_events_on_node;
use crate::KisekiWorld;

const NODES: [u64; 5] = [1, 2, 3, 4, 5];
const FAST: [u64; 2] = [4, 5];
const BUCKETS: usize = 4;
/// A wait of two hours is so long here.
const FASTER: u32 = 600;
const FIRST_WAIT: Duration = Duration::from_secs(12);
const PATIENCE: Duration = Duration::from_secs(120);

/// The leader and the voters of each shard.
type Seen = BTreeMap<String, (Option<u64>, BTreeSet<u64>)>;

#[derive(Debug, Default)]
pub struct Votes {
    shards: Vec<String>,
    /// As it was before any vote moved.
    before: Seen,
    looks: Arc<Mutex<Vec<Seen>>>,
    written: Arc<Mutex<Vec<(u64, String)>>>,
    stop: Arc<AtomicBool>,
    writers: Vec<tokio::task::JoinHandle<()>>,
    watch: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Votes {
    fn drop(&mut self) {
        self.writers
            .iter()
            .chain(&self.watch)
            .for_each(|t| t.abort());
    }
}

async fn look(http: &reqwest::Client, port: u16, shards: &[String]) -> Option<Seen> {
    let mut all = Seen::new();
    for shard in shards {
        let url = format!("http://127.0.0.1:{port}/cluster/shards/{shard}/leader");
        let answer = http.get(&url).send().await.ok()?;
        let answer: serde_json::Value = answer.json().await.ok()?;
        let voters = answer["voters"].as_array()?.iter();
        let voters = voters.filter_map(serde_json::Value::as_u64).collect();
        all.insert(shard.clone(), (answer["leader_id"].as_u64(), voters));
    }
    Some(all)
}

/// A majority of its three voters is fast, and so is its leader.
fn is_good((leader, voters): &(Option<u64>, BTreeSet<u64>)) -> bool {
    let fast = voters.iter().filter(|n| FAST.contains(n)).count();
    voters.len() == 3 && fast == 2 && leader.is_some_and(|n| FAST.contains(&n))
}

#[given("a cluster of 5 nodes, of which node-4 and node-5 have fast disks, with hours that take seconds")]
async fn given_cluster(w: &mut KisekiWorld) {
    let mut env = vec![
        (
            "KISEKI_TEST_SHARDS_BY_ITSELF".to_owned(),
            format!("{FASTER},1"),
        ),
        ("KISEKI_AUDIT_CROSS_TENANT_READ".to_owned(), "1".to_owned()),
    ];
    for node in NODES {
        let kind = if FAST.contains(&node) { "fast" } else { "slow" };
        env.push((format!("KISEKI_SYSTEM_DISK_KIND@{node}"), kind.to_owned()));
    }
    let certs = Arc::new(MtlsCerts::generate(&NODES));
    let start = || ClusterHarness::start_mtls_with(5, certs, env);
    let arc = acquire_own("votes", start).await;
    w.cluster.cluster_guard = Some(arc.expect("a cluster").lock_owned().await);
    w.by_itself = ByItself::default();
    w.by_itself.tenant = uuid::Uuid::new_v4();
    // Nothing is split here.
    limits(w, &[]);
}

#[given("four buckets, with splits, merges and moves by themselves turned off")]
async fn given_buckets(w: &mut KisekiWorld) {
    ops(w, &["by-itself", "off"]).expect("shards by-itself off");
    for _ in 0..BUCKETS {
        let bucket = bucket_in(w, 1, 1).await;
        let of = shards(w, 1, &bucket).await;
        w.votes.shards.extend(of);
    }
    let http = reqwest::Client::new();
    let port = cluster(w).node(1).ports.metrics;
    let deadline = Instant::now() + PATIENCE;
    loop {
        let now = look(&http, port, &w.votes.shards).await;
        let settled = |s: &Seen| s.values().all(|(l, v)| l.is_some() && v.len() == 3);
        if let Some(now) = now.filter(settled) {
            w.votes.before = now;
            break;
        }
        assert!(Instant::now() < deadline, "no shard with three voters");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let bad = w.votes.before.values().filter(|s| !is_good(s)).count();
    assert!(bad >= 2, "hardly a vote would move: {:?}", w.votes.before);
}

/// Each node gets its own share of the writes, those without a vote, too.
#[when("clients write to all nodes all the time")]
async fn when_clients_write(w: &mut KisekiWorld) {
    let buckets: Vec<String> = w.by_itself.buckets.iter().map(|(b, _)| b.clone()).collect();
    for node in NODES {
        let http = client(w);
        let urls: Vec<String> = buckets.iter().map(|b| url(w, node, b, "")).collect();
        let (stop, written) = (Arc::clone(&w.votes.stop), Arc::clone(&w.votes.written));
        let buckets = buckets.clone();
        w.votes.writers.push(tokio::spawn(async move {
            for n in 0u64.. {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let at = usize::try_from(n).unwrap() % urls.len();
                let name = format!("moved-{node}-{n}");
                let put = http.put(format!("{}{name}", urls[at])).body(name.clone());
                // Answers for a while, if need be: nothing that is refused is left.
                answered(put).await;
                let name = format!("{}/{name}", buckets[at]);
                written.lock().unwrap().push((node, name));
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }));
    }
    let http = reqwest::Client::new();
    let port = cluster(w).node(1).ports.metrics;
    let (looks, shards) = (Arc::clone(&w.votes.looks), w.votes.shards.clone());
    w.votes.watch = Some(tokio::spawn(async move {
        loop {
            if let Some(now) = look(&http, port, &shards).await {
                looks.lock().unwrap().push(now);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }));
}

#[then("no vote moves for longer than the first wait")]
async fn then_nothing_moves(w: &mut KisekiWorld) {
    // A shard that got its voters one by one waits twice as long.
    tokio::time::sleep(FIRST_WAIT * 3).await;
    let looks = w.votes.looks.lock().unwrap().clone();
    assert!(looks.len() > 20, "{} looks", looks.len());
    let voters =
        |seen: &Seen| -> Vec<BTreeSet<u64>> { seen.values().map(|(_, v)| v.clone()).collect() };
    for now in &looks {
        assert_eq!(voters(now), voters(&w.votes.before));
    }
}

#[when("a cluster admin turns that on with kiseki-admin")]
async fn when_turned_on(w: &mut KisekiWorld) {
    w.votes.looks.lock().unwrap().clear();
    ops(w, &["by-itself", "on"]).expect("shards by-itself on");
}

#[then("each shard gets two voters and a leader on fast disks, one shard after the other, and never has fewer than 3 voters")]
async fn then_votes_move(w: &mut KisekiWorld) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let last = w.votes.looks.lock().unwrap().last().cloned();
        if last.as_ref().is_some_and(|all| all.values().all(is_good)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "before {:?}, now {last:?}",
            w.votes.before
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let looks = w.votes.looks.lock().unwrap().clone();
    for (shard, (_, voters)) in looks.iter().flatten() {
        assert!((3..=4).contains(&voters.len()), "{shard}: {voters:?}");
    }
    // A move takes some 15 looks. The leaders do not agree on the order, so that for a moment
    // there can be one more, but not for as long as a move.
    let with_four = |all: &Seen| all.values().filter(|(_, v)| v.len() == 4).count();
    let counts: Vec<usize> = looks.iter().map(with_four).collect();
    assert!(counts.iter().all(|n| *n <= 2), "{counts:?}");
    let beside = counts.iter().filter(|n| **n > 1).count();
    assert!(beside <= 5, "{beside} looks at two moves: {counts:?}");
}

#[then("every object that was acknowledged is there at every node")]
async fn then_all_is_there(w: &mut KisekiWorld) {
    w.votes.stop.store(true, Ordering::Relaxed);
    for writer in std::mem::take(&mut w.votes.writers) {
        writer.await.expect("a client was refused");
    }
    let written = w.votes.written.lock().unwrap().clone();
    let http = client(w);
    for node in NODES {
        let own = written.iter().filter(|(by, _)| *by == node).count();
        assert!(own > 20, "{own} writes at node-{node}");
        for (_, name) in &written {
            let (bucket, object) = name.split_once('/').unwrap();
            let got = answered(http.get(url(w, node, bucket, object))).await;
            assert_eq!(got.text().await.unwrap(), object, "{name} at node-{node}");
        }
    }
}

/// The voters that a shard has now and had not before were each asked for.
#[then("the audit log says of each vote that the cluster itself asked for it, and what came of it")]
async fn then_on_record(w: &mut KisekiWorld) {
    let last = w.votes.looks.lock().unwrap().last().cloned().unwrap();
    let mut wanted = Vec::new();
    for (shard, (_, had)) in &w.votes.before {
        let has = &last[shard].1;
        for node in has.difference(had) {
            wanted.push(format!("node {node} gets a vote in shard {shard}"));
        }
        for node in had.difference(has) {
            wanted.push(format!("node {node} gives up its vote in shard {shard}"));
        }
    }
    assert!(wanted.len() >= 4, "{wanted:?}");
    let asks = ": requested by the cluster itself, because of its disk";
    let deadline = Instant::now() + PATIENCE;
    for what in &wanted {
        loop {
            let mut said = BTreeSet::new();
            for node in cluster(w).nodes() {
                let events = audit_events_on_node(node).await;
                let text = events.iter().filter_map(|e| e["description"].as_str());
                said.extend(text.filter(|t| t.starts_with(what)).map(str::to_owned));
            }
            let both = [asks, ": done"].map(|end| said.contains(&format!("{what}{end}")));
            if both == [true, true] {
                break;
            }
            assert!(Instant::now() < deadline, "{what}: {said:#?}");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    let (mut given, mut taken) = (0, 0);
    for node in NODES {
        let told = scrape_metrics(cluster(w).node(node)).await;
        let of = |change| {
            let name = format!("kiseki_shard_votes_moved_total{{change=\"{change}\"}}");
            metric_value(&told, &name)
        };
        given += of("given");
        taken += of("taken");
    }
    let half = wanted.len() / 2;
    let least = u64::try_from(half).unwrap();
    assert!(given >= least && taken >= least, "{given} {taken}");
}
