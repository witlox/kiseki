//! How many shards change their voters for a drain at a time, seen on running servers
//! (`I-SF4`, ADR-035 §3).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cucumber::{then, when};

use crate::KisekiWorld;

/// The voters of each shard, as one node had them at a time.
type Voters = BTreeMap<String, BTreeSet<u64>>;

/// Looks at the voters of the shards until it is dropped.
#[derive(Debug)]
pub struct Watch {
    seen: Arc<Mutex<Vec<Voters>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn voters_of(http: &reqwest::Client, port: u16, shards: &[String]) -> Option<Voters> {
    let mut all = Voters::new();
    for shard in shards {
        let url = format!("http://127.0.0.1:{port}/cluster/shards/{shard}/leader");
        let answer = http.get(&url).send().await.ok()?;
        let answer: serde_json::Value = answer.json().await.ok()?;
        let voters = answer["voters"].as_array()?.iter();
        let voters = voters.filter_map(serde_json::Value::as_u64).collect();
        all.insert(shard.clone(), voters);
    }
    Some(all)
}

#[when("somebody looks at the voters of the namespace's shards all the time")]
async fn when_somebody_looks(w: &mut KisekiWorld) {
    let shards = &w.cluster.name_index_state["fwd_shard_ids"];
    let shards: Vec<String> = shards.split(',').map(String::from).collect();
    let port = w.cluster.cluster_guard.as_ref().expect("a cluster");
    let port = port.node(1).ports.metrics;
    let http = reqwest::Client::new();
    let first = voters_of(&http, port, &shards).await;
    let seen = Arc::new(Mutex::new(vec![first.expect("node-1 tells the voters")]));
    let into = Arc::clone(&seen);
    let task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Some(voters) = voters_of(&http, port, &shards).await {
                into.lock().unwrap().push(voters);
            }
        }
    });
    w.cluster.voter_watch = Some(Watch { seen, task });
}

/// Between the promotion of the new voter and the removal of `leaving` a shard has a voter more
/// than it `had`. Two looks at the shards one after the other have to agree: one alone sees the
/// first shard earlier than the last.
#[then(
    regex = r"^the shards that lose node-(\d+) as a voter took their turns, one at a time \(I-SF4\)$"
)]
async fn then_one_at_a_time(w: &mut KisekiWorld, leaving: u64) {
    let watch = w.cluster.voter_watch.take().expect("somebody has looked");
    let deadline = Instant::now() + Duration::from_secs(120);
    let is_over = |all: &Voters| all.values().all(|voters| !voters.contains(&leaving));
    while !watch.seen.lock().unwrap().last().is_some_and(is_over) {
        let last = watch.seen.lock().unwrap().last().cloned();
        assert!(
            Instant::now() < deadline,
            "node-{leaving} still votes: {last:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let seen = watch.seen.lock().unwrap().clone();
    let had = &seen[0];
    let concerned = had.values().filter(|v| v.contains(&leaving)).count();
    assert!(concerned >= 3, "hardly a shard had to wait: {had:?}");
    let in_change = |all: &Voters| -> BTreeSet<String> {
        let changes = |(shard, voters): &(&String, &BTreeSet<u64>)| {
            voters.contains(&leaving) && voters.len() > had[*shard].len()
        };
        all.iter()
            .filter(changes)
            .map(|(shard, _)| shard.clone())
            .collect()
    };
    let mut others_waited = false;
    for two in seen.windows(2) {
        let both: Vec<_> = in_change(&two[0])
            .intersection(&in_change(&two[1]))
            .cloned()
            .collect();
        // A tenth of six nodes, but one at least.
        assert!(both.len() <= 1, "I-SF4: {both:?} at a time: {:?}", two[1]);
        let left = two[1].values().filter(|v| v.contains(&leaving)).count();
        others_waited |= both.len() == 1 && left > 1;
    }
    eprintln!("I-SF4: {concerned} shards, {} looks", seen.len());
    assert!(others_waited, "no shard was seen to wait for another");
}

/// A shard whose turn comes late, so that the split is made before it: `leaving` has a vote in
/// it, and another node leads it.
#[when(regex = r"^a shard that node-(\d+) still votes in is split$")]
async fn when_split_meanwhile(w: &mut KisekiWorld, leaving: u64) {
    let watch = w.cluster.voter_watch.as_ref().expect("somebody looks");
    let last = watch.seen.lock().unwrap().last().cloned();
    let last = last.expect("somebody has looked");
    let port = w.cluster.cluster_guard.as_ref().expect("a cluster");
    let port = port.node(1).ports.metrics;
    let http = reqwest::Client::new();
    let mut late = None;
    for (shard, _) in last.iter().rev().filter(|(_, v)| v.contains(&leaving)) {
        let now = leads(&http, port, shard).await;
        if now.is_some_and(|(leader, voters)| leader != leaving && voters.contains(&leaving)) {
            late = Some(shard.clone());
            break;
        }
    }
    let late = late.unwrap_or_else(|| panic!("node-{leaving} votes nowhere: {last:?}"));
    super::multi_node_admin::split_shard(w, late).await;
}

/// The leader of `shard` and its voters, as the node at `port` has them.
async fn leads(http: &reqwest::Client, port: u16, shard: &str) -> Option<(u64, BTreeSet<u64>)> {
    let url = format!("http://127.0.0.1:{port}/cluster/shards/{shard}/leader");
    let answer = http.get(&url).send().await.ok()?;
    let answer: serde_json::Value = answer.json().await.ok()?;
    let voters = answer["voters"].as_array()?.iter();
    let voters = voters.filter_map(serde_json::Value::as_u64).collect();
    Some((answer["leader_id"].as_u64()?, voters))
}

/// The new shard gets its leader when it is in the map, which is when the split was answered.
#[then(regex = r"^node-(\d+) votes in the new shard and is not given it to lead \(I-N2, I-L12\)$")]
async fn then_not_given_to_lead(w: &mut KisekiWorld, leaving: u64) {
    let new = w.cluster.name_index_state["split_right_shard_id"].clone();
    let port = w.cluster.cluster_guard.as_ref().expect("a cluster");
    let port = port.node(1).ports.metrics;
    let http = reqwest::Client::new();
    let (mut voted, mut leaders) = (false, Vec::new());
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if let Some((leader, voters)) = leads(&http, port, &new).await {
            voted |= voters.contains(&leaving);
            if leaders.last() != Some(&leader) {
                leaders.push(leader);
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    eprintln!("I-N2: shard {new} was led by {leaders:?}");
    assert!(
        voted,
        "node-{leaving} was no voter of {new}: it had no choice"
    );
    assert!(!leaders.is_empty(), "nobody leads {new}");
    assert!(
        !leaders.contains(&leaving),
        "node-{leaving} drains: {leaders:?}"
    );
}
