#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `I-L17`, `I-L14`: shards are split and merged while clients of every node
//! write, replace and delete (ADR-033 §3a, ADR-034 §2a).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cucumber::{then, when};
use reqwest::header::HeaderValue;
use reqwest::StatusCode;

use super::multi_node_admin;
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
    /// Returns the token of the write.
    async fn put(&self, key: &str, body: &str) -> HeaderValue {
        let put = self.http.put(format!("{}/{key}", self.here));
        let done = answered(&put.body(body.to_owned()), &self.refused).await;
        assert!(done.status().is_success(), "PUT {key}: {}", done.status());
        // I-V5: with the token of this write no node misses it.
        let token = done.headers()["x-kiseki-perspective"].clone();
        self.is_there(key, body, &token).await;
        self.written.fetch_add(1, Ordering::Relaxed);
        token
    }

    /// The other node has the object, as this client last wrote it.
    async fn is_there(&self, key: &str, body: &str, token: &HeaderValue) {
        let get = self.http.get(format!("{}/{key}", self.there));
        let read = answered(&get.header("x-kiseki-perspective", token), &self.refused).await;
        assert_eq!(read.status(), StatusCode::OK, "GET {key} after its PUT");
        assert_eq!(read.text().await.unwrap(), body, "GET {key} after its PUT");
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
            let token = self.put(&key, &format!("{key}, first")).await;
            made.insert(key, format!("w{}-{n}, first", self.name));
            let Some(earlier) = u64::checked_sub(n, 5) else {
                continue;
            };
            let key = format!("w{}-{earlier}", self.name);
            if earlier % 3 == 0 {
                self.put(&key, &format!("{key}, second")).await;
                made.insert(key.clone(), format!("{key}, second"));
            } else if earlier % 3 == 1 {
                self.is_there(&key, &made[&key], &token).await;
                let delete = self.http.delete(format!("{}/{key}", self.here));
                let done = answered(&delete, &self.refused).await.status();
                assert!(done.is_success(), "DELETE {key}: {done}");
                made.remove(&key);
            }
        }
        made
    }
}

/// Clients of every node at work, while the admin changes the shards.
struct Load {
    stop: Arc<AtomicBool>,
    refused: Arc<AtomicUsize>,
    written: Arc<AtomicUsize>,
    clients: Vec<tokio::task::JoinHandle<BTreeMap<String, String>>>,
}

impl Load {
    async fn start(w: &KisekiWorld) -> Self {
        let bucket = &w.cluster.name_index_state["fwd_bucket"];
        let guard = w.cluster.cluster_guard.as_ref().expect("a cluster");
        let nodes: Vec<_> = guard
            .nodes()
            .map(|n| (n.s3_base.clone(), n.http.clone()))
            .collect();
        let (stop, refused): (Arc<AtomicBool>, Arc<_>) = Default::default();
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
        let clients = clients.collect();
        let mut load = Self {
            stop,
            refused,
            written,
            clients,
        };
        load.more().await;
        load
    }

    /// Let 20 writes happen. Not by the clock: how much a slow disk lets
    /// through differs.
    async fn more(&mut self) {
        let enough = self.written.load(Ordering::Relaxed) + 20;
        let deadline = Instant::now() + RETRY_FOR;
        while self.written.load(Ordering::Relaxed) < enough {
            // They go on until they are told to stop.
            let mut clients = self.clients.iter();
            if let Some(i) = clients.position(tokio::task::JoinHandle::is_finished) {
                let failed = self.clients.remove(i).await;
                panic!("a client failed: {}", failed.unwrap_err());
            }
            assert!(Instant::now() < deadline, "too few writes");
            tokio::time::sleep(RETRY).await;
        }
    }

    /// Stop the clients, and note what there has to be.
    async fn end(self, w: &mut KisekiWorld) {
        self.stop.store(true, Ordering::Release);
        let mut made = BTreeMap::new();
        for client in self.clients {
            let done = client.await;
            made.extend(done.unwrap_or_else(|e| panic!("a client failed: {e}")));
        }
        let refused = self.refused.load(Ordering::Relaxed);
        eprintln!(
            "under load: {} objects, {refused} answers of 503",
            made.len()
        );
        let made = serde_json::to_string(&made).unwrap();
        let state = &mut w.cluster.name_index_state;
        state.insert("split_objects".into(), made);
    }
}

fn shards_of(w: &KisekiWorld) -> Vec<String> {
    let shards = w.cluster.name_index_state["fwd_shard_ids"].split(',');
    shards.map(str::to_owned).collect()
}

#[when("clients write, replace and delete objects on every node while the admin splits each of the namespace's shards, and a new one")]
async fn when_split_under_load(w: &mut KisekiWorld) {
    let mut shards = shards_of(w);
    let mut load = Load::start(w).await;
    // Last, a shard that a split made: its log began with half a range.
    for i in 0..=shards.len() {
        multi_node_admin::split_shard(w, shards[i].clone()).await;
        if i == 0 {
            shards.push(w.cluster.name_index_state["split_right_shard_id"].clone());
        }
        load.more().await;
    }
    load.end(w).await;
}

/// The first shard goes into the second and that into the third, which is
/// split, and its lower half goes into the upper one.
#[when("clients write, replace and delete objects on every node while the admin merges three shards into one, splits it, and merges it back")]
async fn when_merged_under_load(w: &mut KisekiWorld) {
    let mut shards = shards_of(w);
    shards.truncate(3);
    let start = multi_node_admin::range_of(w, &shards[0]).await.0;
    let end = multi_node_admin::range_of(w, &shards[2]).await.1;
    let mut load = Load::start(w).await;
    multi_node_admin::merge_shards(w, &shards[0], &shards[1]).await;
    load.more().await;
    // The order that the admin names them in says nothing.
    multi_node_admin::merge_shards(w, &shards[2], &shards[1]).await;
    load.more().await;
    multi_node_admin::split_shard(w, shards[2].clone()).await;
    let last = w.cluster.name_index_state["split_right_shard_id"].clone();
    load.more().await;
    multi_node_admin::merge_shards(w, &shards[2], &last).await;
    load.more().await;
    load.end(w).await;

    assert_eq!(multi_node_admin::range_of(w, &last).await, (start, end));
    for shard in &shards {
        let (start, end) = multi_node_admin::range_of(w, shard).await;
        assert_eq!(start, end, "{shard} was merged and has keys");
    }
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

/// No object is lost, none is there that was deleted, and no name is listed
/// twice. That no write is in two logs is what `split_keeps_the_state.rs` checks.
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
            loop {
                let read = answered(&get, &AtomicUsize::new(0)).await;
                let read = read.text().await.unwrap();
                if &read == body {
                    break;
                }
                // Without a token a read may be 5 s old (I-CS2), and the list
                // of keys does not show that an object was replaced.
                let late = Instant::now() >= deadline;
                assert!(!late, "{key} on node-{}: {read:?}", node.node_id);
                tokio::time::sleep(RETRY).await;
            }
        }
    }
}
