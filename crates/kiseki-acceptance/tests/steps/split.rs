#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `I-L17`: a shard is split while clients of every node write, replace and
//! delete (ADR-033 §3a).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cucumber::{then, when};
use reqwest::StatusCode;

use crate::KisekiWorld;

/// What an S3 client does with a 503, and for how long at most.
const RETRY: Duration = Duration::from_millis(100);
const RETRY_FOR: Duration = Duration::from_secs(60);

/// Send until the answer is no 503. No other failure is allowed at any time.
async fn answered(request: &reqwest::RequestBuilder, refused: &AtomicUsize) -> reqwest::Response {
    let deadline = Instant::now() + RETRY_FOR;
    loop {
        let began = Instant::now();
        let sent = request.try_clone().unwrap().send().await.unwrap();
        if sent.status() != StatusCode::SERVICE_UNAVAILABLE {
            return sent;
        }
        assert!(Instant::now() < deadline, "503 for {RETRY_FOR:?}");
        refused.fetch_add(1, Ordering::Relaxed);
        // Which one, and why: a run that has many of them can then be judged.
        let (asked, why) = (request.try_clone().unwrap().build().unwrap(), sent.text());
        let why = why.await.unwrap_or_default();
        let (method, path) = (asked.method(), asked.url().path());
        eprintln!("503 after {:?}: {method} {path}: {why}", began.elapsed());
        tokio::time::sleep(RETRY).await;
    }
}

struct Client {
    http: reqwest::Client,
    /// The bucket on the node that it writes to, and on another one.
    here: String,
    there: String,
    name: u64,
    stop: Arc<AtomicBool>,
    refused: Arc<AtomicUsize>,
    /// Writes of all clients so far.
    written: Arc<AtomicUsize>,
}

impl Client {
    async fn put(&self, key: &str, body: &str) {
        let put = self.http.put(format!("{}/{key}", self.here));
        let done = answered(&put.body(body.to_owned()), &self.refused).await;
        assert!(done.status().is_success(), "PUT {key}: {}", done.status());
        // I-V5: with the token of this write no node misses it.
        let token = done.headers()["x-kiseki-perspective"].clone();
        let get = self.http.get(format!("{}/{key}", self.there));
        let read = answered(&get.header("x-kiseki-perspective", token), &self.refused).await;
        assert_eq!(read.status(), StatusCode::OK, "GET {key} after its PUT");
        assert_eq!(read.text().await.unwrap(), body, "GET {key} after its PUT");
        self.written.fetch_add(1, Ordering::Relaxed);
    }

    /// Write new objects, and replace and delete some, until told to stop.
    /// Returns what there has to be then.
    async fn run(self) -> BTreeMap<String, String> {
        let mut made = BTreeMap::new();
        for n in 0.. {
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            let key = format!("w{}-{n}", self.name);
            self.put(&key, &format!("{key}, first")).await;
            made.insert(key, format!("w{}-{n}, first", self.name));
            let Some(earlier) = u64::checked_sub(n, 5) else {
                continue;
            };
            let key = format!("w{}-{earlier}", self.name);
            if earlier % 3 == 0 {
                self.put(&key, &format!("{key}, second")).await;
                made.insert(key.clone(), format!("{key}, second"));
            } else if earlier % 3 == 1 {
                let delete = self.http.delete(format!("{}/{key}", self.here));
                let done = answered(&delete, &self.refused).await.status();
                assert!(done.is_success(), "DELETE {key}: {done}");
                made.remove(&key);
            }
        }
        made
    }
}

#[when("clients write, replace and delete objects on every node while the admin splits each of the namespace's shards, and a new one")]
async fn when_split_under_load(w: &mut KisekiWorld) {
    let state = &w.cluster.name_index_state;
    let (bucket, shards) = (state["fwd_bucket"].clone(), state["fwd_shard_ids"].clone());
    let nodes: Vec<_> = {
        let guard = w.cluster.cluster_guard.as_ref().expect("a cluster");
        let nodes = guard.nodes();
        nodes.map(|n| (n.s3_base.clone(), n.http.clone())).collect()
    };
    let (stop, refused) = (Arc::default(), Arc::default());
    let written = Arc::new(AtomicUsize::new(0));
    let clients = nodes.iter().enumerate().map(|(i, (base, http))| {
        let there = &nodes[(i + 1) % nodes.len()].0;
        let client = Client {
            http: http.clone(),
            here: format!("{base}/{bucket}"),
            there: format!("{there}/{bucket}"),
            name: i as u64,
            stop: Arc::clone(&stop),
            refused: Arc::clone(&refused),
            written: Arc::clone(&written),
        };
        tokio::spawn(client.run())
    });
    let clients: Vec<_> = clients.collect();
    // Not by the clock: how much a slow disk lets through differs.
    let more = async |n: usize| {
        let enough = written.load(Ordering::Relaxed) + n;
        let deadline = Instant::now() + RETRY_FOR;
        while written.load(Ordering::Relaxed) < enough {
            assert!(Instant::now() < deadline, "too few writes");
            tokio::time::sleep(RETRY).await;
        }
    };
    more(20).await;
    // Last, a shard that a split made: the range in its log is not the map's.
    let mut shards: Vec<_> = shards.split(',').map(str::to_owned).collect();
    for i in 0..=shards.len() {
        super::multi_node_admin::split_shard(w, shards[i].clone()).await;
        if i == 0 {
            shards.push(w.cluster.name_index_state["split_right_shard_id"].clone());
        }
        more(20).await;
    }
    stop.store(true, Ordering::Release);
    let mut made = BTreeMap::new();
    for client in clients {
        made.extend(client.await.expect("a client failed"));
    }
    let refused = refused.load(Ordering::Relaxed);
    eprintln!(
        "split under load: {} objects, {refused} answers of 503",
        made.len()
    );
    let made = serde_json::to_string(&made).unwrap();
    let state = &mut w.cluster.name_index_state;
    state.insert("split_objects".into(), made);
}

/// What the node lists, or why it does not.
async fn listed(http: &reqwest::Client, bucket: &str) -> Result<Vec<String>, String> {
    let url = format!("{bucket}?list-type=2&max-keys=100000");
    let answer = http.get(&url).send().await.map_err(|e| e.to_string())?;
    if !answer.status().is_success() {
        return Err(answer.status().to_string());
    }
    let list: serde_json::Value = answer.json().await.map_err(|e| e.to_string())?;
    let mut keys: Vec<String> = (list["contents"].as_array().expect("contents").iter())
        .map(|o| o["key"].as_str().expect("a key").to_owned())
        // A replaced object stays without a name, and is listed by its id.
        .filter(|key| uuid::Uuid::parse_str(key).is_err())
        .collect();
    keys.sort_unstable();
    Ok(keys)
}

/// No object is lost, none is there that was deleted, and none twice.
#[then("every node has exactly the objects that the clients were told of")]
async fn then_exactly_the_objects(w: &mut KisekiWorld) {
    let state = &w.cluster.name_index_state;
    let made: BTreeMap<String, String> = serde_json::from_str(&state["split_objects"]).unwrap();
    let keys: Vec<&String> = made.keys().collect();
    let guard = w.cluster.cluster_guard.as_ref().expect("a cluster");
    for node in guard.nodes() {
        let bucket = format!("{}/{}", node.s3_base, state["fwd_bucket"]);
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let there = listed(&node.http, &bucket).await;
            if there
                .as_ref()
                .is_ok_and(|t| t.iter().eq(keys.iter().copied()))
            {
                break;
            }
            let late = Instant::now() >= deadline;
            assert!(!late, "node-{}: {there:?}\nexpected {keys:?}", node.node_id);
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        for (key, body) in &made {
            let get = node.http.get(format!("{bucket}/{key}"));
            let read = answered(&get, &AtomicUsize::new(0)).await;
            let read = read.text().await.unwrap();
            assert_eq!(&read, body, "{key} on node-{}", node.node_id);
        }
    }
}
