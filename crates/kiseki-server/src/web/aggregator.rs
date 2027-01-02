//! Metrics aggregator — scrapes peer nodes and caches results.
//!
//! Each node periodically fetches `/metrics` and `/health` from all
//! known peers. The UI serves the merged cluster-wide view from
//! local + cached peer data.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_common::cluster_nodes::{ClusterNodes, NodeAddresses};
use kiseki_common::FjallStoreTier;
use tokio::sync::RwLock;

use super::admin_extra::http_status_of;

/// What a node says to `/health`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Says {
    Well,
    /// It answers, and serves no data: it has not got the system master key yet.
    NoMasterKey,
    /// Something else, or nothing in time.
    Nothing,
    /// This node has only just started, and has asked nobody.
    NotAsked,
}

impl Says {
    fn of(status: Option<u16>) -> Self {
        match status {
            Some(200) => Self::Well,
            Some(503) => Self::NoMasterKey,
            _ => Self::Nothing,
        }
    }
}

/// Cached metrics snapshot from a single node.
#[derive(Clone, Debug, serde::Serialize)]
pub struct NodeSnapshot {
    /// Node identifier.
    pub node_id: String,
    /// Node address (for display).
    pub address: String,
    /// Whether the node is healthy.
    pub healthy: bool,
    /// Why it is not.
    pub says: Says,
    /// `None`: it gave none, so nothing is known of how it is.
    #[serde(flatten)]
    pub figures: Option<Figures>,
    /// When this node was asked.
    #[serde(skip)]
    pub fetched_at: Instant,
}

/// What a node answers to `/metrics`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Figures {
    /// Raw Prometheus metrics text.
    pub metrics_text: String,
    /// Parsed key metrics for the dashboard.
    pub summary: NodeSummary,
}

impl From<String> for Figures {
    fn from(metrics_text: String) -> Self {
        let summary = parse_summary(&metrics_text);
        Self {
            metrics_text,
            summary,
        }
    }
}

impl NodeSnapshot {
    fn new(address: &str, says: Says, figures: Option<Figures>, asked: Instant) -> Self {
        Self {
            node_id: address.to_owned(),
            address: address.to_owned(),
            healthy: says == Says::Well,
            says,
            figures,
            fetched_at: asked,
        }
    }

    /// Nothing, if it gave no figures.
    #[must_use]
    pub fn metrics_text(&self) -> &str {
        let figures = self.figures.as_ref();
        figures.map_or("", |figures| &figures.metrics_text)
    }

    /// It answers, and does not say how it is.
    #[must_use]
    pub fn gives_no_figures(&self) -> bool {
        self.figures.is_none() && matches!(self.says, Says::Well | Says::NoMasterKey)
    }
}

/// Parsed summary metrics for quick dashboard display.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct NodeSummary {
    /// Raft entries applied.
    pub raft_entries: u64,
    /// Chunk bytes written.
    pub chunk_write_bytes: u64,
    /// Chunk bytes read.
    pub chunk_read_bytes: u64,
    /// Gateway requests total.
    pub gateway_requests: u64,
    /// Active transport connections.
    pub transport_connections: i64,
    /// Shard delta count (aggregate).
    pub shard_deltas: u64,
    /// Chunk-store device bytes used (GH #115).
    pub storage_used_bytes: u64,
    /// Chunk-store device total capacity.
    pub storage_total_bytes: u64,
    /// Logical bytes addressed by clients (dedup numerator).
    pub storage_logical_bytes: u64,
    /// Unique stored payload bytes (dedup denominator).
    pub storage_physical_bytes: u64,
    /// Unique chunk count.
    pub storage_chunk_count: u64,
    /// Metadata tier on-disk bytes (system disk, ADR-030 guardrail).
    pub storage_meta_bytes: u64,
    /// Small-object inline tier on-disk bytes (system disk).
    pub storage_small_bytes: u64,
    /// Fast-tier (`NVMe`) used / total bytes (ADR-024 per-class).
    pub storage_tier_fast_used: u64,
    /// Fast-tier (`NVMe`) total bytes.
    pub storage_tier_fast_total: u64,
    /// Bulk-tier (`SSD`) used bytes.
    pub storage_tier_bulk_used: u64,
    /// Bulk-tier (`SSD`) total bytes.
    pub storage_tier_bulk_total: u64,
    /// Cold-tier (`HDD`) used bytes.
    pub storage_tier_cold_used: u64,
    /// Cold-tier (`HDD`) total bytes.
    pub storage_tier_cold_total: u64,
    /// What shares a disk with the system. Empty in the sum of all nodes.
    pub shared_disk: Vec<String>,
}

/// Cluster-wide metrics aggregator.
pub struct MetricsAggregator {
    /// Cached snapshots keyed by node address.
    snapshots: Arc<RwLock<HashMap<String, NodeSnapshot>>>,
    /// Scrape interval.
    interval: Duration,
    /// Stale threshold — snapshots older than this are marked unhealthy.
    stale_threshold: Duration,
    /// This node's address.
    local_addr: String,
    /// This node.
    me: u64,
    /// Each node of the cluster, this one too, and where its metrics are.
    nodes: ClusterNodes,
}

impl MetricsAggregator {
    /// Create a new aggregator.
    #[must_use]
    pub fn new(local_addr: String, interval_secs: u64) -> Self {
        Self {
            snapshots: Arc::new(RwLock::new(HashMap::new())),
            interval: Duration::from_secs(interval_secs),
            // A round takes as long as the slowest node, and each is there for that long.
            stale_threshold: Duration::from_secs(interval_secs) + ANSWER_WITHIN * 3,
            local_addr,
            me: 0,
            nodes: ClusterNodes::default(),
        }
    }

    /// For node `me` of a cluster of `nodes`, `me` among them.
    #[must_use]
    pub fn with_nodes(mut self, me: u64, nodes: ClusterNodes) -> Self {
        self.me = me;
        self.nodes = nodes;
        self
    }

    /// Where this node is, as the others know it.
    #[must_use]
    pub fn local_addr(&self) -> &str {
        &self.local_addr
    }

    /// Get a handle to the shared snapshot cache (for API handlers).
    #[must_use]
    pub fn snapshots(&self) -> Arc<RwLock<HashMap<String, NodeSnapshot>>> {
        Arc::clone(&self.snapshots)
    }

    /// Update the local node's snapshot from in-process metrics.
    pub async fn update_local(&self, metrics_text: String, has_master_key: bool) {
        let says = if has_master_key {
            Says::Well
        } else {
            Says::NoMasterKey
        };
        let figures = Some(metrics_text.into());
        let snapshot = NodeSnapshot::new(&self.local_addr, says, figures, Instant::now());
        let mut cache = self.snapshots.write().await;
        cache.insert(self.local_addr.clone(), snapshot);
    }

    /// Asks all others at once: one that hangs does not make what is known of the others old.
    pub async fn scrape(&self) {
        let mut others = self.addresses();
        others.remove(&self.local_addr);
        futures::future::join_all(others.iter().map(|peer| self.scrape_peer(peer))).await;
        // Of a node that is not one of the cluster any more nothing is shown.
        let mut cache = self.snapshots.write().await;
        cache.retain(|addr, _| *addr == self.local_addr || others.contains(addr));
    }

    fn addresses(&self) -> BTreeSet<String> {
        self.by_node().into_iter().map(|(_, addr)| addr).collect()
    }

    /// Where the metrics of each node are.
    fn by_node(&self) -> Vec<(u64, String)> {
        let nodes = self.nodes.who_can_have();
        let of = |(id, at): (u64, &NodeAddresses)| Some((id, at.metrics.clone()?));
        nodes.iter().filter_map(of).collect()
    }

    /// Scrape a single peer and cache the result.
    pub async fn scrape_peer(&self, peer_addr: &str) {
        let metrics_url = format!("http://{peer_addr}/metrics");
        let health_url = format!("http://{peer_addr}/health");

        let asked = Instant::now();
        let (status, metrics_text) =
            tokio::join!(answers(&health_url), reqwest_get_body(&metrics_url));
        let figures = metrics_text.map(Figures::from);
        let snapshot = NodeSnapshot::new(peer_addr, Says::of(status), figures, asked);

        let mut cache = self.snapshots.write().await;
        cache.insert(peer_addr.to_owned(), snapshot);
    }

    /// What is known of each node (for the API).
    pub async fn all_snapshots(&self) -> Vec<NodeSnapshot> {
        let cache = self.snapshots.read().await;
        let now = Instant::now();
        let known = cache.values().map(|s| {
            let mut s = s.clone();
            if now.duration_since(s.fetched_at) > self.stale_threshold {
                s.healthy = false;
                s.says = Says::Nothing;
            }
            s
        });
        let unasked = self.addresses().into_iter();
        let unasked = unasked.filter(|addr| !cache.contains_key(addr));
        let unasked = unasked.map(|addr| NodeSnapshot::new(&addr, Says::NotAsked, None, now));
        known.chain(unasked).collect()
    }

    /// What each node said last. One that cannot be told from another is not in it: on a machine
    /// with several nodes only this one can be.
    pub async fn said(&self) -> BTreeMap<u64, Says> {
        let all = self.all_snapshots().await;
        let nodes = self.by_node();
        let of = |(id, addr): &(u64, String)| {
            let same = nodes.iter().filter(|(_, other)| other == addr);
            if same.count() > 1 && *id != self.me {
                return None;
            }
            let node = all.iter().find(|node| node.address == *addr)?;
            Some((*id, node.says))
        };
        nodes.iter().filter_map(of).collect()
    }

    /// Get the cluster-wide summary (aggregated across all nodes).
    pub async fn cluster_summary(&self) -> ClusterSummary {
        ClusterSummary::of(&self.all_snapshots().await)
    }

    /// Scrape interval for the background task.
    #[must_use]
    pub fn interval(&self) -> Duration {
        self.interval
    }
}

/// Cluster-wide aggregated summary.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ClusterSummary {
    pub total_nodes: usize,
    pub healthy_nodes: usize,
    /// Each node whose metadata or small files share a disk with the system, and which.
    pub shared_disks: Vec<String>,
    /// Of the nodes that gave figures.
    pub aggregate: NodeSummary,
}

impl ClusterSummary {
    pub(crate) fn of(snapshots: &[NodeSnapshot]) -> Self {
        let total_nodes = snapshots.len();
        let healthy_nodes = snapshots.iter().filter(|s| s.healthy).count();

        let mut total = NodeSummary::default();
        for s in snapshots.iter().filter_map(|s| s.figures.as_ref()) {
            total.raft_entries += s.summary.raft_entries;
            total.chunk_write_bytes += s.summary.chunk_write_bytes;
            total.chunk_read_bytes += s.summary.chunk_read_bytes;
            total.gateway_requests += s.summary.gateway_requests;
            total.transport_connections += s.summary.transport_connections;
            total.shard_deltas += s.summary.shard_deltas;
            total.storage_used_bytes += s.summary.storage_used_bytes;
            total.storage_total_bytes += s.summary.storage_total_bytes;
            total.storage_logical_bytes += s.summary.storage_logical_bytes;
            total.storage_physical_bytes += s.summary.storage_physical_bytes;
            total.storage_chunk_count += s.summary.storage_chunk_count;
            total.storage_meta_bytes += s.summary.storage_meta_bytes;
            total.storage_small_bytes += s.summary.storage_small_bytes;
            total.storage_tier_fast_used += s.summary.storage_tier_fast_used;
            total.storage_tier_fast_total += s.summary.storage_tier_fast_total;
            total.storage_tier_bulk_used += s.summary.storage_tier_bulk_used;
            total.storage_tier_bulk_total += s.summary.storage_tier_bulk_total;
            total.storage_tier_cold_used += s.summary.storage_tier_cold_used;
            total.storage_tier_cold_total += s.summary.storage_tier_cold_total;
        }

        let shares = |s: &NodeSnapshot| {
            let stores = &s.figures.as_ref()?.summary.shared_disk;
            (!stores.is_empty()).then(|| format!("{}: {}", s.address, stores.join(", ")))
        };
        Self {
            total_nodes,
            healthy_nodes,
            shared_disks: snapshots.iter().filter_map(shares).collect(),
            aggregate: total,
        }
    }
}

/// Parse key metrics from Prometheus text format.
fn parse_summary(text: &str) -> NodeSummary {
    let mut summary = NodeSummary::default();
    for line in text.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if let Some((key, val)) = line.split_once(' ') {
            let v: f64 = val.trim().parse().unwrap_or(0.0);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            match key {
                "kiseki_raft_entries_total" => summary.raft_entries = v as u64,
                "kiseki_chunk_write_bytes_total" => summary.chunk_write_bytes = v as u64,
                "kiseki_chunk_read_bytes_total" => summary.chunk_read_bytes = v as u64,
                "kiseki_transport_connections_active" => summary.transport_connections = v as i64,
                "kiseki_storage_device_used_bytes" => summary.storage_used_bytes = v as u64,
                "kiseki_storage_device_total_bytes" => summary.storage_total_bytes = v as u64,
                "kiseki_storage_logical_bytes" => summary.storage_logical_bytes = v as u64,
                "kiseki_storage_physical_bytes" => summary.storage_physical_bytes = v as u64,
                "kiseki_storage_chunk_count" => summary.storage_chunk_count = v as u64,
                "kiseki_storage_meta_bytes" => summary.storage_meta_bytes = v as u64,
                "kiseki_storage_small_bytes" => summary.storage_small_bytes = v as u64,
                "kiseki_storage_tier_fast_used_bytes" => summary.storage_tier_fast_used = v as u64,
                "kiseki_storage_tier_fast_total_bytes" => {
                    summary.storage_tier_fast_total = v as u64;
                }
                "kiseki_storage_tier_bulk_used_bytes" => summary.storage_tier_bulk_used = v as u64,
                "kiseki_storage_tier_bulk_total_bytes" => {
                    summary.storage_tier_bulk_total = v as u64;
                }
                "kiseki_storage_tier_cold_used_bytes" => summary.storage_tier_cold_used = v as u64,
                "kiseki_storage_tier_cold_total_bytes" => {
                    summary.storage_tier_cold_total = v as u64;
                }
                _ => {
                    if key.starts_with("kiseki_gateway_requests_total") {
                        summary.gateway_requests += v as u64;
                    } else if key.starts_with("kiseki_shard_delta_count") {
                        summary.shard_deltas += v as u64;
                    } else if key.starts_with(crate::shared_disk::METRIC) && v > 0.0 {
                        // Only the stores that there are: a peer's text goes into a page.
                        let is = |store: &FjallStoreTier| {
                            key.ends_with(&format!("{{store=\"{}\"}}", store.as_label()))
                        };
                        let store = crate::shared_disk::APART.into_iter().find(is);
                        let name = store.map(crate::shared_disk::plain_name);
                        summary.shared_disk.extend(name.map(str::to_owned));
                    }
                }
            }
        }
    }
    summary
}

/// With what status a GET of `url` is answered. What the body says does not count.
async fn answers(url: &str) -> Option<u16> {
    let answer = tokio::time::timeout(ANSWER_WITHIN, get(url)).await;
    answer.ok().flatten().as_deref().and_then(http_status_of)
}

/// How long a node may take for its whole answer. One whose process hangs still takes
/// connections.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);

/// How long an answer may be. A node's metrics are far below that.
const ANSWER_AT_MOST: usize = 16 << 20;

/// Simple HTTP GET that returns the body as a string.
pub(crate) async fn reqwest_get_body(url: &str) -> Option<String> {
    let answer = tokio::time::timeout(ANSWER_WITHIN, get(url));
    let text = answer.await.ok().flatten()?;
    // Skip HTTP headers.
    let body_start = text.find("\r\n\r\n").map(|i| i + 4)?;
    Some(text[body_start..].to_string())
}

/// The whole answer: status line, headers and body.
#[allow(clippy::items_after_statements)]
async fn get(url: &str) -> Option<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let stream = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::net::TcpStream::connect(extract_host_port(url)?),
    )
    .await
    .ok()?
    .ok()?;

    let path = extract_path(url);
    let host = extract_host_port(url)?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");

    let mut stream = stream;
    stream.write_all(req.as_bytes()).await.ok()?;
    stream.flush().await.ok()?;

    let mut buf = Vec::new();
    let most = u64::try_from(ANSWER_AT_MOST).ok()? + 1;
    stream.take(most).read_to_end(&mut buf).await.ok()?;
    if buf.len() > ANSWER_AT_MOST {
        return None;
    }

    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn extract_host_port(url: &str) -> Option<String> {
    url.strip_prefix("http://")
        .and_then(|rest| rest.split('/').next())
        .map(String::from)
}

fn extract_path(url: &str) -> String {
    url.strip_prefix("http://")
        .and_then(|rest| rest.find('/').map(|i| &rest[i..]))
        .unwrap_or("/")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_metrics(at: impl IntoIterator<Item = (u64, String)>) -> ClusterNodes {
        ClusterNodes::new(crate::cluster_nodes::with(at, |at, addr| {
            at.metrics = Some(addr);
        }))
    }

    #[test]
    fn parse_summary_extracts_metrics() {
        let text = r#"
# HELP kiseki_raft_entries_total Total entries
# TYPE kiseki_raft_entries_total counter
kiseki_raft_entries_total 42
kiseki_chunk_write_bytes_total 1048576
kiseki_chunk_read_bytes_total 524288
kiseki_transport_connections_active 5
kiseki_gateway_requests_total{method="PUT",status="200"} 10
kiseki_gateway_requests_total{method="GET",status="200"} 20
kiseki_shard_delta_count{shard="shard-1"} 100
kiseki_shard_delta_count{shard="shard-2"} 200
"#;
        let s = parse_summary(text);
        assert_eq!(s.raft_entries, 42);
        assert_eq!(s.chunk_write_bytes, 1_048_576);
        assert_eq!(s.chunk_read_bytes, 524_288);
        assert_eq!(s.transport_connections, 5);
        assert_eq!(s.gateway_requests, 30);
        assert_eq!(s.shard_deltas, 300);
    }

    /// A node that says itself that it is not ready has a body too.
    #[tokio::test]
    async fn a_node_is_healthy_only_if_its_health_answers_200() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (status, says) in [
            ("200 OK", Says::Well),
            ("503 Service Unavailable", Says::NoMasterKey),
            ("404 Not Found", Says::Nothing),
            ("500 Internal Server Error", Says::Nothing),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let peer = listener.local_addr().unwrap().to_string();
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let mut asked = [0; 1024];
                    let _ = stream.read(&mut asked).await;
                    let body = "OK or 200, whatever it says";
                    let length = body.len();
                    let answer =
                        format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\n\r\n{body}");
                    let _ = stream.write_all(answer.as_bytes()).await;
                }
            });
            let agg = MetricsAggregator::new("127.0.0.1:9090".into(), 10);
            agg.scrape_peer(&peer).await;
            let seen = &agg.all_snapshots().await[0];
            assert_eq!(seen.says, says, "{status}");
            assert_eq!(seen.healthy, says == Says::Well, "{status}");
        }
    }

    /// One that takes a connection and never answers.
    #[tokio::test]
    async fn a_node_that_hangs_does_not_hold_up_the_others() {
        let mut hanging = Vec::new();
        let mut peers = Vec::new();
        for _ in 0..3 {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            peers.push(listener.local_addr().unwrap().to_string());
            hanging.push(listener);
        }
        let agg = MetricsAggregator::new("127.0.0.1:9090".into(), 10)
            .with_nodes(0, with_metrics((1..).zip(peers)));
        // In seconds, and not by `ANSWER_WITHIN`, which is what this is about.
        let asked = tokio::time::timeout(Duration::from_secs(10), agg.scrape()).await;
        asked.expect("one that hangs holds up all");
        let all = agg.all_snapshots().await;
        assert_eq!(all.len(), 3);
        assert!(all.iter().all(|seen| seen.says == Says::Nothing));
    }

    /// One whose `/metrics` hangs is well, and nobody knows how full it is.
    #[tokio::test]
    async fn a_node_without_figures_has_none() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut asked = [0; 1024];
                let length = stream.read(&mut asked).await.unwrap_or(0);
                if asked[..length].starts_with(b"GET /health") {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\nOK").await;
                }
            }
        });
        let agg = MetricsAggregator::new("node-1".into(), 10);
        agg.scrape_peer(&peer).await;
        let seen = &agg.all_snapshots().await[0];
        assert!(seen.healthy && seen.gives_no_figures(), "{seen:?}");
    }

    /// One that came later is shown, and one that is no node of the cluster any more is not.
    #[tokio::test]
    async fn the_page_shows_the_nodes_there_are_now() {
        let nodes = with_metrics([(1, "a:1".into()), (2, "127.0.0.1:1".into())]);
        let agg = MetricsAggregator::new("a:1".into(), 10).with_nodes(1, nodes.clone());
        agg.update_local(String::new(), true).await;
        agg.scrape().await;
        assert_eq!(
            agg.said().await,
            [(1, Says::Well), (2, Says::Nothing)].into()
        );
        let now = [(1, "a:1".into()), (3, "127.0.0.1:2".into())];
        nodes.replace(crate::cluster_nodes::with(now, |at, addr| {
            at.metrics = Some(addr);
        }));
        assert_eq!(
            agg.said().await,
            [(1, Says::Well), (3, Says::NotAsked)].into()
        );
        agg.scrape().await;
        let shown = agg.all_snapshots().await;
        let mut shown: Vec<_> = shown.iter().map(|node| node.address.as_str()).collect();
        shown.sort_unstable();
        assert_eq!(shown, ["127.0.0.1:2", "a:1"]);
    }

    #[tokio::test]
    async fn a_node_that_nobody_has_asked_is_known_to_be_there() {
        let nodes = vec![(1, "a:1".into()), (2, "b:1".into()), (3, "b:1".into())];
        let agg = MetricsAggregator::new("a:1".into(), 10).with_nodes(1, with_metrics(nodes));
        agg.update_local(String::new(), true).await;
        let summary = agg.cluster_summary().await;
        assert_eq!((summary.healthy_nodes, summary.total_nodes), (1, 2));
        let all = agg.all_snapshots().await;
        let b = all.iter().find(|node| node.address == "b:1").unwrap();
        assert_eq!((b.says, b.healthy), (Says::NotAsked, false));
        // Which of the two at one address has answered, nobody can say.
        assert_eq!(agg.said().await, [(1, Says::Well)].into());
    }

    #[tokio::test]
    async fn an_answer_without_end_is_none() {
        use tokio::io::AsyncWriteExt;
        for (length, taken) in [(1 << 20, true), (17 << 20, false)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/metrics", listener.local_addr().unwrap());
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
                let _ = stream.write_all(&vec![b'x'; length]).await;
                let _ = stream.shutdown().await;
                let _ = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await;
            });
            assert_eq!(reqwest_get_body(&url).await.is_some(), taken, "{length}");
        }
    }

    /// This node too, when somebody looks at its own page.
    #[tokio::test]
    async fn this_node_is_not_well_without_the_master_key() {
        let agg = MetricsAggregator::new("node-1".into(), 10);
        agg.update_local(String::new(), false).await;
        let seen = &agg.all_snapshots().await[0];
        assert!(!seen.healthy && seen.says == Says::NoMasterKey);
    }

    #[test]
    fn extract_host_port_works() {
        assert_eq!(
            extract_host_port("http://10.0.0.1:9090/metrics"),
            Some("10.0.0.1:9090".into())
        );
    }

    #[test]
    fn extract_path_works() {
        assert_eq!(extract_path("http://10.0.0.1:9090/metrics"), "/metrics");
        assert_eq!(extract_path("http://10.0.0.1:9090"), "/");
    }

    #[tokio::test]
    async fn aggregator_local_update() {
        let agg = MetricsAggregator::new("127.0.0.1:9090".into(), 10);
        agg.update_local("kiseki_raft_entries_total 99\n".into(), true)
            .await;
        let snaps = agg.all_snapshots().await;
        assert_eq!(snaps.len(), 1);
        let figures = snaps[0].figures.as_ref().unwrap();
        assert_eq!(figures.summary.raft_entries, 99);
        assert!(snaps[0].healthy);
    }

    #[tokio::test]
    async fn cluster_summary_aggregates() {
        let agg = MetricsAggregator::new("node-1".into(), 10);
        agg.update_local("kiseki_raft_entries_total 10\n".into(), true)
            .await;
        // Manually insert a "peer" snapshot.
        {
            let snaps = agg.snapshots();
            let mut cache = snaps.write().await;
            cache.insert(
                "node-2".into(),
                NodeSnapshot::new(
                    "node-2",
                    Says::Well,
                    Some("kiseki_raft_entries_total 20\n".to_owned().into()),
                    Instant::now(),
                ),
            );
        }
        let summary = agg.cluster_summary().await;
        assert_eq!(summary.total_nodes, 2);
        assert_eq!(summary.healthy_nodes, 2);
        assert_eq!(summary.aggregate.raft_entries, 30);
        assert_eq!(summary.shared_disks, [""; 0]);
    }

    /// The name of the gauge and its label are those that a node reports by.
    #[tokio::test]
    async fn a_node_that_shares_a_disk_is_in_the_summary() {
        let metrics = crate::metrics::KisekiMetrics::new();
        let shared = [FjallStoreTier::SmallObject, FjallStoreTier::ChunkMeta];
        crate::shared_disk::report(&shared, &metrics);
        let agg = MetricsAggregator::new("node-1".into(), 10);
        agg.update_local(metrics.encode(), true).await;
        let summary = agg.cluster_summary().await;
        let mut told = summary.shared_disks;
        assert_eq!(told.len(), 1, "{told:?}");
        let told = told.remove(0);
        assert!(told.starts_with("node-1: "), "{told}");
        assert!(
            told.contains("small files") && told.contains("chunk metadata"),
            "{told}"
        );
        assert!(!told.contains("file metadata"), "{told}");
        let other = "kiseki_node_shared_disk{store=\"<script>\"} 1\n";
        assert_eq!(parse_summary(other).shared_disk, [""; 0]);
    }
}
