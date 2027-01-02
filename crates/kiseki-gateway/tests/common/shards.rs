//! A gateway on a real Raft log with one voter, whose namespace has several shards.
#![allow(dead_code)] // Each test file uses a part of it

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::hydrate;
use super::lists::{self, anybody_does_everything, person, Kept, NS, TENANT};

use kiseki_chunk::store::ChunkStore;
use kiseki_common::ids::{NamespaceId, NodeId, OrgId, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::leased::files_here;
use kiseki_composition::namespace::Namespace;
use kiseki_composition::naming::NameKeySource as _;
use kiseki_composition::HydratorRegistry;
use kiseki_control::shard_topology::{NamespaceShardMapStore, ShardRange, ShardTopologyConfig};
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::mem_gateway::{ControlReadIndex, InMemoryGateway, StalenessTerms};
use kiseki_gateway::ops::GatewayOps as _;
use kiseki_gateway::tenant_key_cache::TenantKeyCache;
use kiseki_log::counts::ClosedShard;
use kiseki_log::raft_shard_store::LeaseHooks;
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::LogOps as _;
use kiseki_log::RaftShardStore;

/// What a split makes.
pub const NEW: ShardId = ShardId(uuid::Uuid::from_u128(99));
/// Every namespace's own shard, as in a server. It is not in the map.
pub const BOOT: ShardId = ShardId(uuid::Uuid::from_u128(1));

/// The gateway's view of the control plane.
#[derive(Default)]
pub struct Control {
    pub terms: Mutex<StalenessTerms>,
    /// What the control plane has, and what of it this node has.
    pub index: AtomicU64,
    pub applied: AtomicU64,
}

#[async_trait::async_trait]
impl ControlReadIndex for Control {
    async fn read_index(&self) -> Result<u64, String> {
        Ok(self.index.load(Ordering::SeqCst))
    }
    fn applied_index(&self) -> u64 {
        self.applied.load(Ordering::SeqCst)
    }
    async fn staleness_terms(&self, _: NamespaceId, _: OrgId) -> StalenessTerms {
        *self.terms.lock().unwrap()
    }
}

pub struct There {
    pub log: Arc<RaftShardStore>,
    pub map: Arc<NamespaceShardMapStore>,
    pub hydrators: HydratorRegistry,
    pub kept: Arc<Kept>,
    pub control: Arc<Control>,
    pub gw: Arc<InMemoryGateway>,
    pub addr: String,
    /// How long this node still serves, if it goes.
    pub drains: Arc<Mutex<Option<u64>>>,
    _dir: tempfile::TempDir,
}

/// A cut or a merge is many writes to the disk. With 40 of these tests at once half of the merges
/// took 3.6 s on a fast disk, and the slowest 7.8 s.
const LONG: Duration = Duration::from_secs(60);

impl There {
    /// A namespace whose keys are in several shards.
    pub async fn new() -> Self {
        Self::with_keys(hydrate::tenant_keys()).await
    }

    pub async fn with_keys(keys: Arc<TenantKeyCache>) -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = port.local_addr().unwrap().to_string();
        drop(port);
        // In memory if it can: none of this is about the disk, and beside a build a slow one has
        // taken longer than a read waits.
        let dir = tempfile::tempdir_in("/dev/shm").or_else(|_| tempfile::tempdir());
        let dir = dir.unwrap();
        let peers = BTreeMap::from([(1, addr.clone())]);
        // Of one voter nobody can ask for more.
        std::env::set_var("KISEKI_MIN_ACKS", "1");
        // As long as a server may be told to wait for a shard's answer: that takes several writes
        // to the disk, and a slow one takes longer for them than the second that is the default.
        std::env::set_var("KISEKI_GATEWAY_READ_RETRY_BUDGET_MS", "2500");
        let log = RaftShardStore::new(1, peers, Some(dir.path().to_path_buf()));
        let log = Arc::new(log);
        // It has a runtime of its own, which must not end inside of another one.
        std::mem::forget(Arc::clone(&log));
        let map = Arc::new(NamespaceShardMapStore::new());
        let config = ShardTopologyConfig::default();
        map.create_namespace(&NS.0.to_string(), TENANT, &config, &[NodeId(1)], Some(3))
            .unwrap();
        let ranges = map.get(&NS.0.to_string(), TENANT).unwrap().shards;
        assert!(ranges.len() > 1, "{ranges:?}");

        let store = CompositionStore::new().with_log(Arc::clone(&log) as _);
        store.add_namespace(namespace(NS, TENANT, BOOT));
        let key = SystemMasterKey::new([0; 32], KeyEpoch(1));
        let gw = InMemoryGateway::new(store, kiseki_chunk::arc_async(ChunkStore::new()), key)
            .with_tenant_keys(Arc::clone(&keys));
        gw.set_shard_map(Arc::clone(&map), None);
        let kept = Kept::stored(vec![anybody_does_everything()]);
        gw.set_rights_source(Arc::clone(&kept) as _);
        let control = Arc::new(Control::default());
        gw.set_control_read_index(Arc::clone(&control) as _);
        let hydrators =
            HydratorRegistry::new(gw.compositions_handle(), Arc::clone(&log) as _, None)
                .with_name_keys(keys);
        let of = gw.compositions_handle();
        let drains = Arc::new(Mutex::new(None));
        let left = Arc::clone(&drains);
        log.set_lease_hooks(LeaseHooks {
            files_here: Arc::new(move |shard, at, files| {
                Box::pin(files_here(Arc::clone(&of), shard, at, files))
            }),
            drains_for: Arc::new(move || *left.lock().unwrap()),
        });
        let there = Self {
            log,
            map,
            hydrators,
            kept,
            control,
            gw: Arc::new(gw),
            addr,
            drains,
            _dir: dir,
        };
        there.create(BOOT);
        there.open(&ranges).await;
        there.answers(BOOT).await;
        there.hydrators.register(BOOT);
        there
    }

    pub fn create(&self, shard: ShardId) {
        let config = ShardConfig::default();
        (self.log).create_shard(shard, TENANT, NodeId(1), config, Some(&self.addr));
        self.log.initialize_shard(shard).unwrap();
    }

    /// Make the shards that the map has.
    pub async fn open(&self, ranges: &[ShardRange]) {
        for range in ranges {
            self.create(range.shard_id);
        }
        for range in ranges {
            let shard = range.shard_id;
            self.answers(shard).await;
            let (start, end) = (range.range_start, range.range_end);
            self.log.tell_range(shard, start, end).await.unwrap();
            self.hydrators.register(shard);
        }
    }

    pub async fn leads(&self, shard: ShardId) {
        eventually("a leader", || self.log.is_shard_leader(shard)).await;
    }

    /// The shard is there and answers. A new leader first gathers what was acknowledged, with
    /// several writes to its disk. A request waits a second for that and no longer, and a slow
    /// disk may need more.
    async fn answers(&self, shard: ShardId) {
        self.leads(shard).await;
        let answers = async {
            while let Err(why) = self.log.rights_barrier(shard, &[]).await {
                eprintln!("{shard:?} does not answer yet: {why}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let answered = tokio::time::timeout(Duration::from_secs(30), answers).await;
        answered.expect("a leader that answers");
    }

    pub async fn put(&self, name: &str, data: &[u8]) -> kiseki_common::ids::CompositionId {
        let mut put = lists::request(&person("anna"), name, None);
        put.data = data.to_vec();
        self.gw.write(put).await.unwrap().composition_id
    }

    /// The shard that has the name, and what the map says of its keys.
    pub async fn mapped(&self, name: &str) -> (ShardId, [u8; 32], [u8; 32]) {
        let key = self.key_of(name).await;
        let map = self.map.get(&NS.0.to_string(), TENANT).unwrap();
        let shard = kiseki_control::shard_topology::route_to_shard(&map, &key).unwrap();
        let of = map.shards.iter().find(|r| r.shard_id == shard).unwrap();
        (shard, of.range_start, of.range_end)
    }

    pub async fn key_of(&self, name: &str) -> [u8; 32] {
        let keys = hydrate::tenant_keys().name_key(TENANT).await.unwrap();
        keys.token(NS, name).0
    }

    pub fn mapped_shards(&self) -> Vec<ShardId> {
        let map = self.map.get(&NS.0.to_string(), TENANT).unwrap();
        map.shards.iter().map(|range| range.shard_id).collect()
    }

    /// Cut the shard that has `name` in two, so that the new one starts with it. The map
    /// does not have it yet.
    pub async fn cut_at(&self, name: &str) -> (ShardId, [u8; 32]) {
        let ((of, _, _), key) = (self.mapped(name).await, self.key_of(name).await);
        self.log
            .create_child_shard(NEW, TENANT, of, Some(&self.addr))
            .unwrap();
        self.log.initialize_shard(NEW).unwrap();
        self.leads(NEW).await;
        self.log.begin_split(of, 1, NEW, key).await.unwrap();
        let until = Instant::now() + LONG;
        while !self.log.is_born(NEW).await {
            assert!(Instant::now() < until, "the new shard was never born");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.hydrators.register(NEW);
        (of, key)
    }

    pub fn record(&self, of: ShardId, key: [u8; 32]) {
        let new = (NEW, NodeId(1), vec![NodeId(1)]);
        self.map.record_split(&NS.0.to_string(), of, key, new);
    }

    /// Merge the lowest shard into the next one.
    pub async fn merge(&self) -> ShardId {
        let shards = self.mapped_shards();
        self.merge_into(shards[0], shards[1]).await
    }

    /// Merge `lower` into the next one.
    pub async fn merge_into(&self, lower: ShardId, upper: ShardId) -> ShardId {
        self.log.begin_merge(lower, 1, upper).await.unwrap();
        let until = Instant::now() + LONG;
        loop {
            // It asks for what it lacks.
            let answer = self.log.join(upper, lower).await;
            if self.log.has_joined(upper, lower).await {
                self.map.record_merge(lower, upper);
                return lower;
            }
            assert!(Instant::now() < until, "never merged: {answer:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The other shard counts for the merged one from now on (ADR-034 §2b).
    pub async fn end_merge(&self, lower: ShardId) {
        let upper = self.log.splits(lower).await.unwrap();
        let upper = upper.begun().unwrap().child;
        self.log.seal_counts(lower, 1).await.unwrap();
        assert!(self.log.take_counts(upper).await.unwrap());
        self.log.end_split(lower, 1).await.unwrap();
    }

    /// Nobody uses the merged shard's log any more.
    pub async fn close(&self, lower: ShardId) {
        let of = self.log.splits(lower).await.unwrap();
        let gave_to = of.children().iter().map(|part| part.shard).collect();
        let tenant = TENANT;
        self.log.is_closed(lower, ClosedShard { tenant, gave_to });
        self.hydrators.unregister(lower);
        self.log.retire_shard(lower);
    }

    /// The living references that the shard counts.
    pub async fn counts(&self, shard: ShardId) -> u64 {
        let rows = self.log.cluster_chunk_state_iter(shard).await.unwrap();
        let living = rows.iter().filter(|(_, _, row)| !row.tombstoned);
        living.map(|(_, _, row)| row.refcount).sum()
    }
}

pub fn namespace(id: NamespaceId, tenant_id: OrgId, shard_id: ShardId) -> Namespace {
    Namespace {
        id,
        tenant_id,
        shard_id,
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    }
}

pub async fn eventually(what: &str, is_so: impl Fn() -> bool) {
    let until = Instant::now() + LONG;
    while !is_so() {
        assert!(Instant::now() < until, "never: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
