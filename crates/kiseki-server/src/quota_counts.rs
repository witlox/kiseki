//! What each node counts by itself of what a quota limits, and the others have to know (`I-T2`;
//! ADR-025, amendment of 2026-12-30): the parts of uploads that are not complete. Other nodes do not
//! see them in the log.
//!
//! While some tenant has a quota, each node asks all the others once a second.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_common::ids::NamespaceId;
use kiseki_composition::composition::CompositionStore;
use kiseki_gateway::mem_gateway::PartsElsewhere;
use kiseki_proto::v1 as pb;

use crate::cluster_control::hold_registry::ControlRaftRegistry;
use crate::cluster_control::OpenRaftControlStore;

/// How often the others are asked.
const EVERY: Duration = Duration::from_secs(1);

/// So long an answer may take.
const ANSWER_WITHIN: Duration = Duration::from_millis(900);

/// A node that has not told for so long has nothing.
const LASTS: Duration = Duration::from_secs(3);

/// The rows are counted anew so long after the node started, and then once a day.
pub(crate) const RECOUNT_AFTER: Duration = Duration::from_secs(10 * 60);
const RECOUNT_EVERY: Duration = Duration::from_secs(24 * 3600);

/// After each thousand rows. So it is a hundred thousand rows a second at most: clients come first.
pub(crate) const RECOUNT_RESTS: Duration = Duration::from_millis(10);

/// By namespace, in bytes.
type Parts = HashMap<NamespaceId, u64>;

/// The other nodes.
#[async_trait::async_trait]
pub(crate) trait Others: Send + Sync {
    fn all(&self) -> Vec<u64>;
    async fn ask(&self, node: u64) -> Result<Parts, String>;
}

/// What the others said last.
pub(crate) struct QuotaCounts<O> {
    others: O,
    heard: parking_lot::Mutex<HashMap<u64, (Instant, Parts)>>,
}

impl<O: Others> QuotaCounts<O> {
    pub(crate) fn new(others: O) -> Arc<Self> {
        let heard = parking_lot::Mutex::default();
        Arc::new(Self { others, heard })
    }

    /// Ask as long as the node runs, whenever `needed` says that there is a quota.
    pub(crate) async fn run<F: std::future::Future<Output = bool>>(
        self: Arc<Self>,
        needed: impl Fn() -> F,
    ) {
        let mut tick = tokio::time::interval(EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if needed().await {
                self.ask().await;
            }
        }
    }
}

#[async_trait::async_trait]
impl<O: Others> PartsElsewhere for QuotaCounts<O> {
    fn parts(&self) -> Parts {
        let mut all = Parts::new();
        let heard = self.heard.lock();
        for (_, parts) in heard.values().filter(|(at, _)| at.elapsed() < LASTS) {
            for (namespace, bytes) in parts {
                let sum = all.entry(*namespace).or_default();
                *sum = sum.saturating_add(*bytes);
            }
        }
        all
    }

    async fn ask(&self) {
        let asked = self.others.all().into_iter().map(|node| async move {
            // It was so at some time after this.
            let at = Instant::now();
            match tokio::time::timeout(ANSWER_WITHIN, self.others.ask(node)).await {
                Ok(Ok(parts)) => {
                    let mut heard = self.heard.lock();
                    // Two can ask at a time, and the later answer be the older one.
                    if heard.get(&node).is_none_or(|(last, _)| *last < at) {
                        heard.insert(node, (at, parts));
                    }
                }
                Ok(Err(error)) => tracing::debug!(node, %error, "quota: a node does not tell"),
                Err(_) => tracing::debug!(node, "quota: a node takes too long to tell"),
            }
        });
        futures::future::join_all(asked).await;
    }
}

/// Over the internal RPC, on a connection that is kept.
pub(crate) struct ByRpc {
    registry: Arc<ControlRaftRegistry>,
    open: parking_lot::Mutex<HashMap<u64, crate::storage_admin::AdminClient>>,
}

impl ByRpc {
    pub(crate) fn new(registry: Arc<ControlRaftRegistry>) -> Self {
        let open = parking_lot::Mutex::default();
        Self { registry, open }
    }
}

#[async_trait::async_trait]
impl Others for ByRpc {
    fn all(&self) -> Vec<u64> {
        self.registry.other_nodes().collect()
    }

    async fn ask(&self, node: u64) -> Result<Parts, String> {
        let open = self.open.lock().get(&node).cloned();
        let mut client = if let Some(client) = open {
            client
        } else {
            let client = self.registry.connect(node).await;
            client.map_err(|e| e.message().to_owned())?
        };
        let told = client.quota_counts(pb::QuotaCountsRequest {}).await;
        match told {
            Ok(told) => {
                self.open.lock().insert(node, client);
                Ok(heard(told.into_inner()))
            }
            Err(e) => {
                self.open.lock().remove(&node);
                Err(e.message().to_owned())
            }
        }
    }
}

fn heard(told: pb::QuotaCountsResponse) -> Parts {
    let mut parts = Parts::new();
    for of in told.parts {
        if let Ok(namespace) = uuid::Uuid::from_slice(&of.namespace_id) {
            parts.insert(NamespaceId(namespace), of.bytes);
        }
    }
    parts
}

/// What this node tells the others.
pub(crate) fn told(compositions: &CompositionStore) -> pb::QuotaCountsResponse {
    let parts = compositions.rooms().parts().into_iter();
    let parts = parts.map(|(namespace, bytes)| pb::PartsOfUploads {
        namespace_id: namespace.0.as_bytes().to_vec(),
        bytes,
    });
    pb::QuotaCountsResponse {
        parts: parts.collect(),
    }
}

/// Whether there is any quota, by this node's copy of the control plane.
pub(crate) async fn needed(store: Arc<OpenRaftControlStore>) -> bool {
    store.state().has_quotas().await
}

/// Goes through all rows once in a while and corrects the sums that quotas are judged by. They
/// should never be wrong: then this logs an error.
pub(crate) async fn recount(compositions: Arc<CompositionStore>, after: Duration, rests: Duration) {
    /// The server that shuts down drops this task, and then waits for the thread.
    struct Stops(Arc<AtomicBool>);
    impl Drop for Stops {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let stops = Stops(Arc::default());
    tokio::time::sleep(after).await;
    loop {
        let (store, stopped) = (Arc::clone(&compositions), Arc::clone(&stops.0));
        let counted = tokio::task::spawn_blocking(move || {
            store.count_anew(&|| {
                std::thread::sleep(rests);
                !stopped.load(Ordering::Relaxed)
            })
        });
        match counted.await {
            Ok(Ok(wrong)) => {
                for (namespace, by) in wrong {
                    tracing::error!(namespace = %namespace.0, ?by, "quota: what a namespace has was counted wrong, and is corrected");
                }
            }
            Ok(Err(error)) => tracing::warn!(%error, "quota: the rows could not be counted"),
            Err(_) => tracing::error!("quota: counting the rows panicked"),
        }
        tokio::time::sleep(RECOUNT_EVERY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_common::ids::{CompositionId, OrgId, ShardId};
    use kiseki_composition::composition::Composition;
    use kiseki_composition::node::Node;
    use kiseki_composition::persistent::{CompositionStorage as _, FjallStorage};

    const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(5));
    const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(1));

    /// Node 2 says these one after the other, and then the last one again. Node 3 never
    /// answers, and node 4 refuses.
    struct Three(parking_lot::Mutex<Vec<u64>>);

    #[async_trait::async_trait]
    impl Others for Three {
        fn all(&self) -> Vec<u64> {
            vec![2, 3, 4]
        }
        async fn ask(&self, node: u64) -> Result<Parts, String> {
            match node {
                2 => {
                    let mut say = self.0.lock();
                    let bytes = if say.len() > 1 { say.remove(0) } else { say[0] };
                    Ok(Parts::from([(NS, bytes)]))
                }
                3 => std::future::pending().await,
                _ => Err("no".into()),
            }
        }
    }

    fn parts(counts: &QuotaCounts<Three>, of: NamespaceId) -> u64 {
        counts.parts().get(&of).copied().unwrap_or(0)
    }

    #[tokio::test]
    async fn a_node_goes_by_what_the_others_said_last() {
        let counts = QuotaCounts::new(Three(parking_lot::Mutex::new(vec![7, 9])));
        assert_eq!(parts(&counts, NS), 0);
        let began = Instant::now();
        counts.ask().await;
        assert!(began.elapsed() < LASTS, "one that hangs holds nobody up");
        assert_eq!(parts(&counts, NS), 7);
        counts.ask().await;
        assert_eq!(parts(&counts, NS), 9);
        assert_eq!(parts(&counts, NamespaceId(uuid::Uuid::from_u128(6))), 0);
    }

    /// A node that is gone does not hold on to what its uploads had.
    #[tokio::test]
    async fn who_says_nothing_for_three_seconds_has_nothing() {
        let counts = QuotaCounts::new(Three(parking_lot::Mutex::new(vec![7])));
        let long_ago = Instant::now().checked_sub(LASTS).unwrap();
        for node in [2, 3] {
            let said = (long_ago, Parts::from([(NS, 50)]));
            counts.heard.lock().insert(node, said);
        }
        assert_eq!(parts(&counts, NS), 0);
        counts.ask().await;
        assert_eq!(parts(&counts, NS), 7);
    }

    /// Nobody is asked while there is no quota.
    #[tokio::test]
    async fn nobody_is_asked_for_nothing() {
        for (needed, wanted) in [(false, 0), (true, 7)] {
            let counts = QuotaCounts::new(Three(parking_lot::Mutex::new(vec![7])));
            let run = Arc::clone(&counts).run(|| async move { needed });
            let _ = tokio::time::timeout(Duration::from_millis(200), run).await;
            assert_eq!(parts(&counts, NS), wanted);
        }
    }

    #[test]
    fn what_a_node_tells_is_what_the_others_hear() {
        let store = CompositionStore::new();
        let parts = store.rooms().for_parts(TENANT, NS);
        parts.set(12);
        let write = store.rooms().for_a_write(TENANT, NS);
        write.set(100);
        assert_eq!(heard(told(&store)), Parts::from([(NS, 12)]));
    }

    /// A server that stops waits for its threads, and not until all rows are counted.
    #[test]
    fn a_count_ends_with_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let rows = FjallStorage::open(dir.path()).unwrap();
        let rows = rows.with_eventual_durability(true);
        for id in 0..10_000 {
            let id = CompositionId(uuid::Uuid::from_u128(id));
            rows.put(row(id)).unwrap();
        }
        let store = Arc::new(CompositionStore::with_storage(Box::new(rows)));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.spawn(recount(store, Duration::ZERO, Duration::from_secs(1)));
        std::thread::sleep(Duration::from_millis(500));
        let stops = Instant::now();
        drop(runtime);
        let took = stops.elapsed();
        // The rest that it is in, of ten.
        assert!(took > Duration::from_millis(100), "it had not begun");
        assert!(took < Duration::from_secs(5), "{took:?}");
    }

    fn row(id: CompositionId) -> Composition {
        Composition {
            id,
            tenant_id: TENANT,
            namespace_id: NS,
            shard_id: ShardId(uuid::Uuid::from_u128(1)),
            chunks: Vec::new(),
            version: 1,
            size: 1,
            has_inline_data: false,
            content_type: None,
            chunk_plaintext_lens: Vec::new(),
            chunk_locations: Vec::new(),
            node: Node::default(),
            hashed_key: [0; 32],
            refs_in: None,
        }
    }
}
