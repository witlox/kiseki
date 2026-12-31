//! What each node counts by itself of what a quota limits, and the others have to know (`I-T2`;
//! ADR-025, amendment of 2026-12-30): the parts of uploads that are not complete. Other nodes do not
//! see them in the log.
//!
//! While some tenant has a quota, each node asks all the others once a second.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_composition::composition::CompositionStore;
use kiseki_gateway::mem_gateway::PartsElsewhere;
use kiseki_gateway::rates::{Ops, RateSource, Rates};
use kiseki_proto::v1 as pb;

use crate::cluster_control::current::Current;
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

/// What a node says.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Told {
    parts: Parts,
    /// By tenant: what it asked for in a second.
    ops: HashMap<OrgId, Ops>,
}

/// The other nodes.
#[async_trait::async_trait]
pub(crate) trait Others: Send + Sync {
    fn all(&self) -> Vec<u64>;
    async fn ask(&self, node: u64) -> Result<Told, String>;
}

/// What the others said last.
pub(crate) struct QuotaCounts<O> {
    others: O,
    heard: parking_lot::Mutex<HashMap<u64, (Instant, Told)>>,
}

impl<O: Others> QuotaCounts<O> {
    pub(crate) fn new(others: O) -> Arc<Self> {
        let heard = parking_lot::Mutex::default();
        Arc::new(Self { others, heard })
    }

    /// Ask as long as the node runs, whenever `needed` says that there is a quota, and tell
    /// `rates` what the others were asked.
    pub(crate) async fn run<F: std::future::Future<Output = bool>>(
        self: Arc<Self>,
        rates: Option<Arc<Rates>>,
        needed: impl Fn() -> F,
    ) {
        let mut tick = tokio::time::interval(EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if needed().await {
                // Now, and not after waiting for one that does not answer.
                let here = rates.as_ref().map(|rates| rates.asked());
                self.ask().await;
                if let (Some(rates), Some(here)) = (&rates, here) {
                    let (nodes, asked) = self.elsewhere();
                    rates.heard(here, nodes, asked);
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl<O: Others> PartsElsewhere for QuotaCounts<O> {
    fn parts(&self) -> Parts {
        let mut all = Parts::new();
        let heard = self.heard.lock();
        for (_, told) in heard.values().filter(|(at, _)| at.elapsed() < LASTS) {
            for (namespace, bytes) in &told.parts {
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
                Ok(Ok(told)) => {
                    let mut heard = self.heard.lock();
                    // Two can ask at a time, and the later answer be the older one.
                    if heard.get(&node).is_none_or(|(last, _)| *last < at) {
                        heard.insert(node, (at, told));
                    }
                }
                Ok(Err(error)) => tracing::debug!(node, %error, "quota: a node does not tell"),
                Err(_) => tracing::debug!(node, "quota: a node takes too long to tell"),
            }
        });
        futures::future::join_all(asked).await;
    }
}

impl<O: Others> QuotaCounts<O> {
    /// How many others have told, and what was asked of all of them.
    fn elsewhere(&self) -> (u64, HashMap<OrgId, Ops>) {
        let (mut nodes, mut all) = (0, HashMap::<_, Ops>::new());
        let heard = self.heard.lock();
        for (_, told) in heard.values().filter(|(at, _)| at.elapsed() < LASTS) {
            nodes += 1;
            for (tenant, ops) in &told.ops {
                let sum = all.entry(*tenant).or_default();
                *sum = sum.and(*ops);
            }
        }
        (nodes, all)
    }
}

/// The limits are those of this node's copy of the control plane, however old that is. If it was
/// never confirmed since the node started it is none, and then nobody is held up: who asks for too
/// much for a while has no more of anything afterwards.
pub(crate) struct ByTheControlPlane(pub(crate) Arc<Current>);

#[async_trait::async_trait]
impl RateSource for ByTheControlPlane {
    async fn limits(&self, tenant: OrgId) -> Option<Ops> {
        if !self.0.was_confirmed() {
            return None;
        }
        self.0.store().state().rates_of(tenant).await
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

    async fn ask(&self, node: u64) -> Result<Told, String> {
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

fn heard(said: pb::QuotaCountsResponse) -> Told {
    let mut told = Told::default();
    for of in said.parts {
        if let Ok(namespace) = uuid::Uuid::from_slice(&of.namespace_id) {
            told.parts.insert(NamespaceId(namespace), of.bytes);
        }
    }
    for of in said.ops {
        if let Ok(tenant) = uuid::Uuid::from_slice(&of.tenant_id) {
            let (data, metadata) = (of.data, of.metadata);
            told.ops.insert(OrgId(tenant), Ops { data, metadata });
        }
    }
    told
}

/// What this node tells the others.
pub(crate) fn told(compositions: &CompositionStore, rates: &Rates) -> pb::QuotaCountsResponse {
    let parts = compositions.rooms().parts().into_iter();
    let parts = parts.map(|(namespace, bytes)| pb::PartsOfUploads {
        namespace_id: namespace.0.as_bytes().to_vec(),
        bytes,
    });
    let ops = rates.asked().into_iter();
    let ops = ops.map(|(tenant, asked)| pb::OpsOfTenant {
        tenant_id: tenant.0.as_bytes().to_vec(),
        data: asked.data,
        metadata: asked.metadata,
    });
    pb::QuotaCountsResponse {
        parts: parts.collect(),
        ops: ops.collect(),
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
    use kiseki_audit::operations::Operation;
    use kiseki_common::ids::{CompositionId, ShardId};
    use kiseki_composition::composition::Composition;
    use kiseki_composition::node::Node;
    use kiseki_composition::persistent::{CompositionStorage as _, FjallStorage};
    use kiseki_gateway::rates::Counts;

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
        async fn ask(&self, node: u64) -> Result<Told, String> {
            match node {
                2 => {
                    let mut say = self.0.lock();
                    let bytes = if say.len() > 1 { say.remove(0) } else { say[0] };
                    Ok(said(bytes))
                }
                3 => std::future::pending().await,
                _ => Err("no".into()),
            }
        }
    }

    /// That it has so many bytes, and was asked for as much.
    fn said(bytes: u64) -> Told {
        let ops = Ops {
            data: bytes,
            metadata: 1,
        };
        Told {
            parts: Parts::from([(NS, bytes)]),
            ops: HashMap::from([(TENANT, ops)]),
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
            counts.heard.lock().insert(node, (long_ago, said(50)));
        }
        assert_eq!(parts(&counts, NS), 0);
        assert_eq!(counts.elsewhere(), (0, HashMap::new()));
        counts.ask().await;
        assert_eq!(parts(&counts, NS), 7);
        assert_eq!(counts.elsewhere().0, 1);
    }

    /// One that says nothing of a tenant was asked for nothing, and has its share.
    #[tokio::test]
    async fn what_all_the_others_were_asked_is_added_up() {
        let counts = QuotaCounts::new(Three(parking_lot::Mutex::new(vec![7])));
        for (node, told) in [(2, said(5)), (3, said(8)), (4, Told::default())] {
            counts.heard.lock().insert(node, (Instant::now(), told));
        }
        let (data, metadata) = (13, 2);
        let asked = HashMap::from([(TENANT, Ops { data, metadata })]);
        assert_eq!(counts.elsewhere(), (3, asked));
    }

    /// Nobody is asked while there is no quota.
    #[tokio::test]
    async fn nobody_is_asked_for_nothing() {
        for (needed, wanted) in [(false, 0), (true, 7)] {
            let counts = QuotaCounts::new(Three(parking_lot::Mutex::new(vec![7])));
            let run = Arc::clone(&counts).run(None, || async move { needed });
            let _ = tokio::time::timeout(Duration::from_millis(200), run).await;
            assert_eq!(parts(&counts, NS), wanted);
        }
    }

    struct Two;

    #[async_trait::async_trait]
    impl RateSource for Two {
        async fn limits(&self, _: OrgId) -> Option<Ops> {
            let (data, metadata) = (2, 0);
            Some(Ops { data, metadata })
        }
    }

    /// What they were asked makes this node's part smaller.
    #[tokio::test]
    async fn the_rates_hear_what_the_others_say() {
        for told in [false, true] {
            let counts = QuotaCounts::new(Three(parking_lot::Mutex::new(vec![7])));
            let rates = Rates::new(Arc::new(Two));
            let to = told.then(|| Arc::clone(&rates));
            let run = counts.run(to, || async { true });
            // Node 3 never answers, and that long it is waited for.
            let one = ANSWER_WITHIN + Duration::from_millis(200);
            let _ = tokio::time::timeout(one, run).await;
            // The first one after a while always is.
            for let_in in [true, !told] {
                let asked = rates.let_in(TENANT, Operation::Read, Counts::Yes);
                assert_eq!(asked.await, let_in);
            }
        }
    }

    /// Node 3 does not answer, and meanwhile the second is over in which this node was asked.
    #[tokio::test]
    async fn its_own_numbers_are_as_old_as_those_of_the_others() {
        let counts = QuotaCounts::new(Three(parking_lot::Mutex::new(vec![100])));
        let rates = Rates::new(Arc::new(Two));
        for _ in 0..100 {
            rates.let_in(TENANT, Operation::Read, Counts::Yes).await;
        }
        tokio::time::sleep(Duration::from_millis(1300)).await;
        let run = counts.run(Some(Arc::clone(&rates)), || async { true });
        let one = ANSWER_WITHIN + Duration::from_millis(100);
        let _ = tokio::time::timeout(one, run).await;
        // Both were asked for as much, so each has half.
        assert!(rates.let_in(TENANT, Operation::Read, Counts::Yes).await);
        assert!(!rates.let_in(TENANT, Operation::Read, Counts::Yes).await);
    }

    #[tokio::test]
    async fn what_a_node_tells_is_what_the_others_hear() {
        let store = CompositionStore::new();
        let parts = store.rooms().for_parts(TENANT, NS);
        parts.set(12);
        let write = store.rooms().for_a_write(TENANT, NS);
        write.set(100);
        let rates = Rates::new(Arc::new(Two));
        for _ in 0..12 {
            rates.let_in(TENANT, Operation::Read, Counts::Yes).await;
        }
        rates.let_in(TENANT, Operation::Look, Counts::Yes).await;
        assert_eq!(heard(told(&store, &rates)).parts, said(12).parts);
        // When the second is over.
        tokio::time::sleep(Duration::from_millis(1050)).await;
        assert_eq!(heard(told(&store, &rates)), said(12));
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
