//! Read pins (`I-V4`, ADR-060) in a gateway, on a real Raft log with one voter: a
//! namespace is read as it was when the pin was made, and its own list judges as it is now.
#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(feature = "native")]
#[path = "common/edge.rs"]
#[allow(dead_code)]
mod edge;
#[path = "common/hydrate.rs"]
#[allow(dead_code)]
mod hydrate;
#[path = "common/lists.rs"]
mod lists;

use lists::{anybody_does_everything, person, Kept, NS, TENANT};

use kiseki_chunk::store::ChunkStore;
use kiseki_common::ids::{NamespaceId, NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_common::rights::{Requester, Source};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::namespace::Namespace;
use kiseki_composition::naming::NameKeySource as _;
use kiseki_composition::rights::JudgedBy;
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_composition::HydratorRegistry;
use kiseki_control::shard_topology::{NamespaceShardMapStore, ShardRange, ShardTopologyConfig};
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::master_keys::MasterKeyRing;
use kiseki_gateway::mem_gateway::rights::SeenNow as _;
use kiseki_gateway::mem_gateway::{ControlReadIndex, InMemoryGateway, StalenessTerms};
use kiseki_gateway::ops::{ByPin, GatewayOps as _, MadePin, ObjectRef};
use kiseki_gateway::tenant_key_cache::{
    InProcessTenantKeys, TenantKeyCache, TenantKeyFetcher, TenantKeyMaterial, MAX_TTL,
};
use kiseki_log::pins::{AskedPin, PinAnswer, PinCall, MOST_PINS};
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::LogOps as _;
use kiseki_log::RaftShardStore;

/// What a split makes.
const NEW: ShardId = ShardId(uuid::Uuid::from_u128(99));
/// Every namespace's own shard, as in a server. It is not in the map.
const BOOT: ShardId = ShardId(uuid::Uuid::from_u128(1));
const ALL: (u64, u64) = (0, u64::MAX);

/// The gateway's view of the control plane.
#[derive(Default)]
struct Control {
    terms: Mutex<StalenessTerms>,
    /// What the control plane has, and what of it this node has.
    index: AtomicU64,
    applied: AtomicU64,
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

struct There {
    log: Arc<RaftShardStore>,
    map: Arc<NamespaceShardMapStore>,
    hydrators: HydratorRegistry,
    kept: Arc<Kept>,
    control: Arc<Control>,
    gw: Arc<InMemoryGateway>,
    addr: String,
    _dir: tempfile::TempDir,
}

impl There {
    /// A namespace whose keys are in several shards.
    async fn new() -> Self {
        Self::with_keys(hydrate::tenant_keys()).await
    }

    async fn with_keys(keys: Arc<TenantKeyCache>) -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = port.local_addr().unwrap().to_string();
        drop(port);
        let dir = tempfile::tempdir().unwrap();
        let peers = BTreeMap::from([(1, addr.clone())]);
        // Of one voter nobody can ask for more.
        std::env::set_var("KISEKI_MIN_ACKS", "1");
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
        let there = Self {
            log,
            map,
            hydrators,
            kept,
            control,
            gw: Arc::new(gw),
            addr,
            _dir: dir,
        };
        there.create(BOOT);
        there.open(&ranges).await;
        there.leads(BOOT).await;
        there.hydrators.register(BOOT);
        there
    }

    fn create(&self, shard: ShardId) {
        let config = ShardConfig::default();
        (self.log).create_shard(shard, TENANT, NodeId(1), config, Some(&self.addr));
        self.log.initialize_shard(shard).unwrap();
    }

    /// Make the shards that the map has.
    async fn open(&self, ranges: &[ShardRange]) {
        for range in ranges {
            self.create(range.shard_id);
        }
        for range in ranges {
            let shard = range.shard_id;
            self.leads(shard).await;
            let (start, end) = (range.range_start, range.range_end);
            self.log.tell_range(shard, start, end).await.unwrap();
            self.hydrators.register(shard);
        }
    }

    async fn leads(&self, shard: ShardId) {
        eventually("a leader", || self.log.is_shard_leader(shard)).await;
    }

    async fn put(&self, name: &str, data: &[u8]) -> kiseki_common::ids::CompositionId {
        let mut put = lists::request(&person("anna"), name, None);
        put.data = data.to_vec();
        self.gw.write(put).await.unwrap().composition_id
    }

    async fn pin(&self) -> ByPin {
        let made = self.make(None).await.unwrap();
        ByPin {
            namespace: NS,
            pin: made.id,
        }
    }

    async fn make(&self, ttl_ms: Option<u64>) -> Result<MadePin, GatewayError> {
        self.gw.make_pin(&person("anna"), NS, ttl_ms).await
    }

    async fn read(&self, by: ByPin, name: &str) -> Result<Vec<u8>, GatewayError> {
        self.read_as(&person("anna"), by, ObjectRef::Name(name))
            .await
    }

    async fn read_as(
        &self,
        who: &Requester,
        by: ByPin,
        which: ObjectRef<'_>,
    ) -> Result<Vec<u8>, GatewayError> {
        let read = self.gw.read_pinned(who, by, which, ALL).await;
        read.map(|(_, read)| read.data)
    }

    async fn names(&self, by: ByPin, prefix: &str) -> Vec<String> {
        let listed = self.gw.list_pinned(&person("anna"), by, prefix).await;
        listed.unwrap().into_iter().map(|there| there.key).collect()
    }

    /// The shard that has the name, and what the map says of its keys.
    async fn mapped(&self, name: &str) -> (ShardId, [u8; 32], [u8; 32]) {
        let key = self.key_of(name).await;
        let map = self.map.get(&NS.0.to_string(), TENANT).unwrap();
        let shard = kiseki_control::shard_topology::route_to_shard(&map, &key).unwrap();
        let of = map.shards.iter().find(|r| r.shard_id == shard).unwrap();
        (shard, of.range_start, of.range_end)
    }

    async fn key_of(&self, name: &str) -> [u8; 32] {
        let keys = hydrate::tenant_keys().name_key(TENANT).await.unwrap();
        keys.token(NS, name).0
    }

    fn mapped_shards(&self) -> Vec<ShardId> {
        let map = self.map.get(&NS.0.to_string(), TENANT).unwrap();
        map.shards.iter().map(|range| range.shard_id).collect()
    }

    /// Cut the shard that has `name` in two, so that the new one starts with it. The map
    /// does not have it yet.
    async fn cut_at(&self, name: &str) -> (ShardId, [u8; 32]) {
        let ((of, _, _), key) = (self.mapped(name).await, self.key_of(name).await);
        self.log
            .create_child_shard(NEW, TENANT, of, Some(&self.addr));
        self.log.initialize_shard(NEW).unwrap();
        self.leads(NEW).await;
        self.log.begin_split(of, 1, NEW, key).await.unwrap();
        for _ in 0..500 {
            if self.log.is_born(NEW).await {
                self.hydrators.register(NEW);
                return (of, key);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the new shard was never born");
    }

    fn record(&self, of: ShardId, key: [u8; 32]) {
        let new = (NEW, NodeId(1), vec![NodeId(1)]);
        self.map.record_split(&NS.0.to_string(), of, key, new);
    }

    /// Merge the lowest shard into the next one.
    async fn merge(&self) -> ShardId {
        let shards = self.mapped_shards();
        let (lower, upper) = (shards[0], shards[1]);
        self.log.begin_merge(lower, 1, upper).await.unwrap();
        for _ in 0..500 {
            // It asks for what it lacks.
            let _ = self.log.join(upper, lower).await;
            if self.log.has_joined(upper, lower).await {
                self.map.record_merge(lower, upper);
                return lower;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("never merged");
    }

    async fn pins_in(&self, shard: ShardId) -> usize {
        self.log.pins_here(shard).await.unwrap().len()
    }
}

fn namespace(id: NamespaceId, tenant_id: OrgId, shard_id: ShardId) -> Namespace {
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

async fn eventually(what: &str, is_so: impl Fn() -> bool) {
    for _ in 0..500 {
        if is_so() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never: {what}");
}

fn is_over<T: std::fmt::Debug>(answer: &Result<T, GatewayError>) -> bool {
    matches!(answer, Err(GatewayError::PreconditionFailed(why)) if why.contains("is over"))
}

fn takes_none<T: std::fmt::Debug>(answer: &Result<T, GatewayError>) -> bool {
    matches!(answer, Err(GatewayError::PreconditionFailed(why)) if why.contains("takes no"))
}

fn is_missing<T: std::fmt::Debug>(answer: &Result<T, GatewayError>) -> bool {
    matches!(answer, Err(GatewayError::NotFound(_)))
}

/// @lemma I-V4. What was written, replaced and removed after the pin does not change what
/// is read by it, whichever shard it is in.
#[tokio::test(flavor = "multi_thread")]
async fn a_pin_shows_the_namespace_as_it_was() {
    let there = There::new().await;
    let anna = person("anna");
    let mut olds = Vec::new();
    for n in 0..12 {
        olds.push(
            there
                .put(&format!("n{n:02}"), format!("old {n}").as_bytes())
                .await,
        );
    }
    let by = there.pin().await;
    for n in 0..6 {
        there.put(&format!("n{n:02}"), b"new").await;
    }
    for old in &olds[6..] {
        there.gw.delete(&anna, NS, *old).await.unwrap();
    }
    let late = there.put("n99", b"late").await;

    for (n, id) in olds.iter().enumerate() {
        let (name, old) = (format!("n{n:02}"), format!("old {n}").into_bytes());
        for which in [ObjectRef::Name(&name), ObjectRef::Id(*id)] {
            let read = there.gw.read_pinned(&anna, by, which, ALL).await.unwrap();
            assert_eq!((read.0, &read.1.data), (*id, &old), "{which:?}");
            let told = there.gw.attributes_pinned(&anna, by, which).await.unwrap();
            assert_eq!((told.0, told.1.size), (*id, old.len() as u64), "{which:?}");
        }
        let part = there
            .gw
            .read_pinned(&anna, by, ObjectRef::Name(&name), (1, 2));
        assert_eq!(part.await.unwrap().1.data, b"ld");
    }
    for which in [ObjectRef::Name("n99"), ObjectRef::Id(late)] {
        let read = there.read_as(&anna, by, which).await;
        assert!(is_missing(&read), "{read:?}");
    }
    let all: Vec<String> = (0..12).map(|n| format!("n{n:02}")).collect();
    assert_eq!(there.names(by, "").await, all);
    assert_eq!(there.names(by, "n0").await, all[..10]);

    // Without the pin it is as it is now.
    let now = there.gw.list_named(&anna, NS, None).await.unwrap();
    let now: Vec<String> = now.into_iter().map(|there| there.key).collect();
    assert_eq!(now, ["n00", "n01", "n02", "n03", "n04", "n05", "n99"]);
}

/// ADR-060 D6: a pin keeps what was, and not who may see it.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_reads_by_a_pin_needs_the_right_now() {
    let there = There::new().await;
    let id = there.put("a", b"data").await;
    let by = there.pin().await;
    assert_eq!(there.read(by, "a").await.unwrap(), b"data");

    // It is nobody's in particular.
    let read = there
        .read_as(&person("bert"), by, ObjectRef::Name("a"))
        .await;
    assert_eq!(read.unwrap(), b"data");
    // Of another tenant nobody is told that there is one.
    let stranger = Requester::unidentified(OrgId(uuid::Uuid::from_u128(8)));
    let read = there.read_as(&stranger, by, ObjectRef::Name("a")).await;
    assert!(
        matches!(read, Err(GatewayError::NamespaceNotFound(_))),
        "{read:?}"
    );
    let ended = there.gw.release_pin(&stranger, by).await;
    assert!(
        matches!(ended, Err(GatewayError::NamespaceNotFound(_))),
        "{ended:?}"
    );
    let made = there.gw.make_pin(&stranger, NS, None).await;
    assert!(
        matches!(made, Err(GatewayError::NamespaceNotFound(_))),
        "{made:?}"
    );

    there.kept.set(Some((Vec::new(), Source::Stored)));
    for which in [ObjectRef::Name("a"), ObjectRef::Id(id)] {
        let read = there.read_as(&person("anna"), by, which).await;
        assert!(matches!(read, Err(GatewayError::AccessDenied)), "{read:?}");
    }
    let listed = there.gw.list_pinned(&person("anna"), by, "").await;
    assert!(
        matches!(listed, Err(GatewayError::AccessDenied)),
        "{listed:?}"
    );
    // Who may not know of the namespace makes none, and ends none.
    let nobody = Requester::unidentified(TENANT);
    let made = there.gw.make_pin(&nobody, NS, None).await;
    assert!(matches!(made, Err(GatewayError::AccessDenied)), "{made:?}");
    let ended = there.gw.release_pin(&nobody, by).await;
    assert!(
        matches!(ended, Err(GatewayError::AccessDenied)),
        "{ended:?}"
    );

    // Which rights count cannot be told.
    there.kept.set(None);
    let read = there.read(by, "a").await;
    assert!(
        matches!(read, Err(GatewayError::ServiceUnavailable(_))),
        "{read:?}"
    );
}

/// ADR-060 D6: the list says what whoever set it had seen of the namespace, its own shard
/// included, which has nothing of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_list_that_was_set_before_the_pin_can_be_judged_by() {
    let there = There::new().await;
    let id = there.put("a", b"data").await;
    let set = |seen| *there.kept.judged_by.lock().unwrap() = seen;
    let mut seen = there.gw.seen_now(TENANT, NS).await.unwrap();
    assert!(seen.positions().iter().any(|(shard, _)| *shard == BOOT));
    // Other namespaces are there.
    seen.and(&JudgedBy::of([(BOOT, SequenceNumber(5))]));
    set(seen);
    let by = there.pin().await;
    for which in [ObjectRef::Name("a"), ObjectRef::Id(id)] {
        let read = there.read_as(&person("anna"), by, which).await;
        assert_eq!(read.unwrap(), b"data", "{which:?}");
    }
    assert_eq!(there.names(by, "").await, ["a"]);

    set(JudgedBy::default());
    // One that was set after it. Which ids there are is not told by which answer comes.
    for n in 0..12 {
        there.put(&format!("n{n}"), b"more").await;
    }
    set(there.gw.seen_now(TENANT, NS).await.unwrap());
    let made_up = kiseki_common::ids::CompositionId(uuid::Uuid::from_u128(31_337));
    for which in [
        ObjectRef::Name("a"),
        ObjectRef::Id(id),
        ObjectRef::Id(made_up),
    ] {
        let read = there.read_as(&person("anna"), by, which).await;
        let why = "changed after the read pin was made";
        assert!(
            matches!(&read, Err(GatewayError::ServiceUnavailable(e)) if e.contains(why)),
            "{which:?}: {read:?}"
        );
    }
}

/// `I-T1`: also while a shard of it does not answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_namespace_of_another_tenant_is_as_one_that_is_nowhere() {
    let there = There::new().await;
    let [theirs, nowhere] = [4242, 4243].map(|n| NamespaceId(uuid::Uuid::from_u128(n)));
    let away = ShardId(uuid::Uuid::from_u128(777));
    let of = OrgId(uuid::Uuid::from_u128(8));
    (there.gw.compositions_handle()).add_namespace(namespace(theirs, of, away));
    let anna = person("anna");
    let mut answers = Vec::new();
    for ns in [theirs, nowhere] {
        let by = ByPin {
            namespace: ns,
            pin: uuid::Uuid::from_u128(1),
        };
        let made = there.gw.make_pin(&anna, ns, None).await.map(|_| ());
        let ended = there.gw.release_pin(&anna, by).await;
        let read = there.read_as(&anna, by, ObjectRef::Name("a")).await;
        let said = [made, ended, read.map(|_| ())].map(|a| format!("{:?}", a.unwrap_err()));
        assert!(
            said.iter().all(|a| a.starts_with("NamespaceNotFound")),
            "{said:?}"
        );
        answers.push(said.map(|a| a.replace(&ns.0.to_string(), "it")));
    }
    assert_eq!(answers[0], answers[1]);
}

/// The keys, until the tenant is shredded.
#[derive(Default)]
struct Keys {
    there: InProcessTenantKeys,
    shredded: AtomicBool,
}

#[async_trait::async_trait]
impl TenantKeyFetcher for Keys {
    async fn fetch(&self, tenant: OrgId) -> Result<TenantKeyMaterial, DeltaCodecError> {
        if self.shredded.load(Ordering::SeqCst) {
            return Err(DeltaCodecError::TenantShredded);
        }
        self.there.fetch(tenant).await
    }
}

/// "Gone" and not "try again", though the lists cannot be opened any more either.
#[tokio::test(flavor = "multi_thread")]
async fn after_a_shred_a_pin_says_that_the_data_is_gone() {
    let keys = Arc::new(Keys::default());
    let (gone, start) = (Arc::clone(&keys), std::time::Instant::now());
    let master = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
    let ring = Arc::new(MasterKeyRing::single(master));
    let master = Arc::new(move || Some(Arc::clone(&ring)));
    // What was cached before the shred is too old after it.
    let clock = move || {
        let ahead = if gone.shredded.load(Ordering::SeqCst) {
            3600
        } else {
            0
        };
        start + start.elapsed() + Duration::from_secs(ahead)
    };
    let cache = TenantKeyCache::new(Arc::clone(&keys) as _, master, MAX_TTL);
    let there = There::with_keys(Arc::new(cache.with_clock(Arc::new(clock)))).await;
    there.put("a", b"data").await;
    let by = there.pin().await;
    assert_eq!(there.read(by, "a").await.unwrap(), b"data");

    keys.shredded.store(true, Ordering::SeqCst);
    there.kept.set(None);
    let read = there.read(by, "a").await;
    assert!(
        matches!(read, Err(GatewayError::TenantShredded(_))),
        "{read:?}"
    );
    let made = there.make(None).await;
    assert!(
        matches!(made, Err(GatewayError::TenantShredded(_))),
        "{made:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_released_pin_answers_nothing() {
    let there = There::new().await;
    there.put("a", b"data").await;
    let (by, other) = (there.pin().await, there.pin().await);
    assert_eq!(there.read(by, "a").await.unwrap(), b"data");
    for shard in there.mapped_shards() {
        assert_eq!(there.pins_in(shard).await, 2);
    }

    there.gw.release_pin(&person("bert"), by).await.unwrap();
    for shard in there.mapped_shards() {
        assert_eq!(there.pins_in(shard).await, 1);
    }
    let read = there.read(by, "a").await;
    assert!(is_over(&read), "{read:?}");
    // A node that has just heard that the pin was there, and has not read by it.
    let on_another = there.pin().await;
    assert_eq!(there.read(other, "a").await.unwrap(), b"data");
    for shard in there.mapped_shards() {
        let call = PinCall::Release {
            tenant: TENANT,
            id: on_another.pin,
        };
        there.log.pin_call(shard, call).await.unwrap();
    }
    let read = there.read(on_another, "a").await;
    assert!(is_over(&read), "{read:?}");
    // It has ended in one of its shards, and this node has read by it before.
    let in_part = there.pin().await;
    assert_eq!(there.read(in_part, "a").await.unwrap(), b"data");
    let call = PinCall::Release {
        tenant: TENANT,
        id: in_part.pin,
    };
    let one = there.mapped_shards()[0];
    there.log.pin_call(one, call).await.unwrap();
    // One that is not known yet makes the node ask the shards anew.
    let newer = there.pin().await;
    assert_eq!(there.read(newer, "a").await.unwrap(), b"data");
    let read = there.read(in_part, "a").await;
    assert!(is_over(&read), "{read:?}");
    // Once more is no error, and the other one is there.
    there.gw.release_pin(&person("anna"), by).await.unwrap();
    assert_eq!(there.read(other, "a").await.unwrap(), b"data");

    let made_up = ByPin {
        pin: uuid::Uuid::from_u128(5),
        ..by
    };
    let read = there.read(made_up, "a").await;
    assert!(is_over(&read), "{read:?}");
}

/// ADR-060 D2, D5, `I-K9`.
#[tokio::test(flavor = "multi_thread")]
async fn a_namespace_says_whether_it_takes_pins_and_for_how_long() {
    let there = There::new().await;
    there.put("a", b"data").await;
    let terms = |terms: StalenessTerms| *there.control.terms.lock().unwrap() = terms;
    let lasts = |made: MadePin, ms: u64| ms - 9_000 < made.left_ms && made.left_ms <= ms;

    assert!(lasts(there.make(None).await.unwrap(), 60_000));
    assert!(lasts(there.make(Some(20_000)).await.unwrap(), 20_000));
    assert!(lasts(there.make(Some(u64::MAX)).await.unwrap(), 300_000));
    terms(StalenessTerms {
        longest_pin_ms: Some(30_000),
        ..StalenessTerms::default()
    });
    assert!(lasts(there.make(None).await.unwrap(), 30_000));
    assert!(lasts(there.make(Some(20_000)).await.unwrap(), 20_000));
    let by = there.pin().await;
    assert_eq!(there.read(by, "a").await.unwrap(), b"data");

    // One that ends while it is made.
    let made = there.make(Some(1)).await;
    assert!(
        matches!(made, Err(GatewayError::ServiceUnavailable(_))),
        "{made:?}"
    );
    let made = there.make(Some(0)).await;
    assert!(
        matches!(made, Err(GatewayError::InvalidArgument(_))),
        "{made:?}"
    );

    let none = StalenessTerms {
        longest_pin_ms: Some(0),
        ..StalenessTerms::default()
    };
    let hipaa = StalenessTerms {
        has_hipaa: true,
        ..StalenessTerms::default()
    };
    for refuses in [none, hipaa] {
        terms(refuses);
        let made = there.make(None).await;
        assert!(takes_none(&made), "{made:?}");
        // Those that there are answer nothing either.
        let read = there.read(by, "a").await;
        assert!(takes_none(&read), "{read:?}");
    }
    // Who may not know of the namespace does not hear how it is set either.
    there.kept.set(Some((Vec::new(), Source::Stored)));
    let nobody = Requester::unidentified(TENANT);
    let made = there.gw.make_pin(&nobody, NS, None).await;
    assert!(matches!(made, Err(GatewayError::AccessDenied)), "{made:?}");
    let read = there.read_as(&nobody, by, ObjectRef::Name("a")).await;
    assert!(matches!(read, Err(GatewayError::AccessDenied)), "{read:?}");
    // They can be released all the same.
    there.gw.release_pin(&person("anna"), by).await.unwrap();
    terms(StalenessTerms::default());
    assert!(is_over(&there.read(by, "a").await));
}

/// ADR-060 D1: splits do not wait for pins, and pins stay whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_pin_outlives_a_split_of_its_shards() {
    let there = There::new().await;
    for n in 0..12 {
        there.put(&format!("n{n:02}"), b"old").await;
    }
    let before = there.pin().await;
    let (of, key) = there.cut_at("n05").await;
    // The map does not say it yet: such a pin would lack the keys of the new shard.
    let made = there.make(None).await;
    assert!(
        matches!(made, Err(GatewayError::ServiceUnavailable(_))),
        "{made:?}"
    );
    there.record(of, key);
    for n in 0..12 {
        there.put(&format!("n{n:02}"), b"new").await;
    }
    let after = there.pin().await;
    for n in 0..12 {
        there.put(&format!("n{n:02}"), b"newest").await;
    }

    let all: Vec<String> = (0..12).map(|n| format!("n{n:02}")).collect();
    for name in &all {
        assert_eq!(there.read(before, name).await.unwrap(), b"old", "{name}");
        assert_eq!(there.read(after, name).await.unwrap(), b"new", "{name}");
    }
    assert_eq!(there.names(before, "").await, all);
    assert_eq!(there.names(after, "").await, all);
    // What was made in vain is gone.
    for _ in 0..500 {
        if (there.pins_in(of).await, there.pins_in(NEW).await) == (2, 1) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let counts = (there.pins_in(of).await, there.pins_in(NEW).await);
    panic!("a pin that nobody was told of is still there: {counts:?}");
}

/// ADR-060 D1: who gave its keys away still counts the references of the rows it had, and
/// has an entry of each pin.
#[tokio::test(flavor = "multi_thread")]
async fn a_pin_has_an_entry_in_a_shard_that_was_merged() {
    let there = There::new().await;
    for n in 0..12 {
        there.put(&format!("n{n:02}"), b"old").await;
    }
    let before = there.pin().await;
    let lower = there.merge().await;
    let after = there.pin().await;
    assert_eq!(there.pins_in(lower).await, 2);
    for n in 0..12 {
        there.put(&format!("n{n:02}"), b"new").await;
    }
    for n in 0..12 {
        for by in [before, after] {
            assert_eq!(there.read(by, &format!("n{n:02}")).await.unwrap(), b"old");
        }
    }
    assert_eq!(there.names(before, "").await.len(), 12);
    assert_eq!(there.names(after, "").await.len(), 12);
}

/// ADR-060 D1: and so on down the line.
#[tokio::test(flavor = "multi_thread")]
async fn a_pin_has_an_entry_in_each_shard_of_the_line() {
    let there = There::new().await;
    for n in 0..12 {
        there.put(&format!("n{n:02}"), b"old").await;
    }
    let first = there.merge().await;
    let second = there.merge().await;
    assert_eq!(there.mapped_shards().len(), 1);
    let by = there.pin().await;
    for shard in [first, second] {
        assert_eq!(there.pins_in(shard).await, 1, "{shard:?}");
    }
    assert_eq!(there.names(by, "").await.len(), 12);
}

/// A shard that this node has not heard of may have acknowledged a write.
#[tokio::test(flavor = "multi_thread")]
async fn a_pin_is_made_by_the_map_of_now() {
    let there = There::new().await;
    there.put("a", b"data").await;
    there.pin().await;
    there.control.index.store(1, Ordering::SeqCst);
    let mut made = std::pin::pin!(there.make(None));
    let early = tokio::time::timeout(Duration::from_millis(500), &mut made).await;
    assert!(early.is_err(), "{early:?}");
    there.control.applied.store(1, Ordering::SeqCst);
    made.await.unwrap();
}

/// A pin is of one namespace.
#[tokio::test(flavor = "multi_thread")]
async fn a_pin_answers_nothing_in_another_namespace() {
    let there = There::new().await;
    let id = there.put("a", b"data").await;
    let by = there.pin().await;
    assert_eq!(there.read(by, "a").await.unwrap(), b"data");
    let other = NamespaceId(uuid::Uuid::from_u128(4244));
    (there.gw.compositions_handle()).add_namespace(namespace(other, TENANT, BOOT));
    let config = ShardTopologyConfig::default();
    (there.map)
        .create_namespace(&other.0.to_string(), TENANT, &config, &[NodeId(1)], Some(1))
        .unwrap();
    let ranges = there.map.get(&other.0.to_string(), TENANT).unwrap().shards;
    there.open(&ranges).await;
    let there_by = ByPin {
        namespace: other,
        ..by
    };
    for which in [ObjectRef::Name("a"), ObjectRef::Id(id)] {
        let read = there.read_as(&person("anna"), there_by, which).await;
        assert!(is_over(&read), "{which:?}: {read:?}");
    }
}

/// ADR-060 D7: too many are refused, and nothing is left of what was tried.
#[tokio::test(flavor = "multi_thread")]
async fn a_shard_that_is_full_takes_none() {
    let there = There::new().await;
    let shards = there.mapped_shards();
    let asked = |id| AskedPin {
        id: uuid::Uuid::from_u128(id),
        tenant: TENANT,
        namespace: NS,
        ttl_ms: 300_000,
    };
    let last = *shards.last().unwrap();
    let calls = (0..MOST_PINS as u128).map(|n| {
        let log = Arc::clone(&there.log);
        async move { log.pin_call(last, PinCall::Make(asked(n))).await }
    });
    let made = futures::future::join_all(calls).await;
    let refused = |answer: &Result<_, _>| matches!(answer, Ok(PinAnswer::Made(None)));
    assert!(made.iter().any(refused));

    let made = there.make(None).await;
    assert!(
        matches!(made, Err(GatewayError::InsufficientStorage(_))),
        "{made:?}"
    );
    for _ in 0..500 {
        if there.pins_in(shards[0]).await == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("a pin that nobody was told of is still there");
}

/// ADR-060 D8.
#[tokio::test]
async fn a_server_without_a_raft_log_has_no_pins() {
    let gw = lists::Cluster::new().live(&Kept::stored(vec![anybody_does_everything()]));
    let anna = person("anna");
    let by = ByPin {
        namespace: NS,
        pin: uuid::Uuid::from_u128(5),
    };
    let made = gw.make_pin(&anna, NS, None).await.unwrap_err();
    let ended = gw.release_pin(&anna, by).await.unwrap_err();
    let read = gw.read_pinned(&anna, by, ObjectRef::Name("a"), ALL).await;
    let listed = gw.list_pinned(&anna, by, "").await.unwrap_err();
    for e in [made, ended, read.unwrap_err(), listed] {
        assert!(matches!(e, GatewayError::OperationNotSupported(_)), "{e:?}");
    }
}

/// Over the native API, on both of its bindings.
#[cfg(feature = "native")]
mod over_native {
    use kiseki_audit::operations::Operation::{List, Look, Read};
    use kiseki_audit::operations::{Outcome, Surface};
    use kiseki_gateway::native::grpc::adapter::GrpcAdapter;
    use kiseki_gateway::native::tcp_framed::dispatch::dispatch_verb;
    use kiseki_gateway::native::tcp_framed::TcpFramedPrincipal;
    use kiseki_gateway::native::{ServerImpl, SigningKeys};
    use kiseki_proto::native_contract::wire_tcp_framed::WireStatus;
    use kiseki_proto::native_contract::ConnectionId;
    use kiseki_proto::v1::native as np;
    use np::gateway_data_service_server::GatewayDataService as _;
    use tonic::Code;

    use super::*;
    use crate::edge::Records;

    /// A binding.
    enum Door {
        Grpc(GrpcAdapter),
        Framed(Arc<ServerImpl>),
    }

    impl Door {
        async fn framed<Q: serde::Serialize, A: serde::de::DeserializeOwned>(
            server: &ServerImpl,
            verb: &str,
            asked: &Q,
        ) -> Result<(A, Vec<u8>), Code> {
            let by = TcpFramedPrincipal::new("", ConnectionId(1));
            let asked = postcard::to_allocvec(asked).unwrap();
            let (status, answer, bulk) = dispatch_verb(server, &by, verb, &asked, &[]).await;
            match status {
                WireStatus::Ok => Ok((postcard::from_bytes(&answer).unwrap(), bulk)),
                WireStatus::InvalidArgument => Err(Code::InvalidArgument),
                WireStatus::PreconditionFailed => Err(Code::FailedPrecondition),
                WireStatus::NotFound => Err(Code::NotFound),
                other => panic!("{verb}: {other:?} {}", String::from_utf8_lossy(&answer)),
            }
        }
    }

    macro_rules! verb {
        ($name:ident, $asked:ident, $answer:ident) => {
            async fn $name(&self, asked: np::$asked) -> Result<np::$answer, Code> {
                match self {
                    Self::Grpc(adapter) => {
                        let answer = adapter.$name(tonic::Request::new(asked)).await;
                        answer.map(|a| a.into_inner()).map_err(|why| why.code())
                    }
                    Self::Framed(server) => {
                        let answer = Self::framed(server, stringify!($name), &asked).await;
                        answer.map(|(answer, _)| answer)
                    }
                }
            }
        };
    }

    impl Door {
        verb!(make_read_pin, MakeReadPinRequest, MakeReadPinResponse);
        verb!(
            release_read_pin,
            ReleaseReadPinRequest,
            ReleaseReadPinResponse
        );
        verb!(
            head_object_by_pin,
            HeadObjectByPinRequest,
            HeadObjectResponse
        );
        verb!(
            list_objects_by_pin,
            ListObjectsByPinRequest,
            ListObjectsResponse
        );

        /// The content, and what is said of it.
        async fn get(
            &self,
            asked: np::GetObjectByPinRequest,
        ) -> Result<(Vec<u8>, np::GetObjectResponse), Code> {
            match self {
                Self::Grpc(adapter) => {
                    let got = adapter.get_object_by_pin(tonic::Request::new(asked)).await;
                    let mut got = got.map_err(|why| why.code())?.into_inner();
                    Ok((std::mem::take(&mut got.data), got))
                }
                Self::Framed(server) => {
                    let got = Self::framed(server, "get_object_by_pin", &asked).await;
                    let (said, content): (np::GetObjectResponse, _) = got?;
                    assert!(said.data.is_empty(), "sent twice");
                    Ok((content, said))
                }
            }
        }
    }

    #[allow(clippy::unnecessary_wraps)] // As the field is.
    fn control() -> Option<np::ControlFields> {
        let value = TENANT.0.to_string();
        Some(np::ControlFields {
            tenant_id: Some(kiseki_proto::v1::OrgId { value }),
            idempotency_key: uuid::Uuid::new_v4().as_bytes().to_vec(),
            ..np::ControlFields::default()
        })
    }

    #[allow(clippy::unnecessary_wraps)] // As the field is.
    fn namespace() -> Option<kiseki_proto::v1::NamespaceId> {
        let value = NS.0.to_string();
        Some(kiseki_proto::v1::NamespaceId { value })
    }

    #[allow(clippy::unnecessary_wraps)] // As the field is.
    fn named(name: &str) -> Option<np::PinnedObject> {
        let key = Some(np::pinned_object::Key::Name(name.into()));
        Some(np::PinnedObject { key })
    }

    fn get(pin_id: &[u8], object: Option<np::PinnedObject>) -> np::GetObjectByPinRequest {
        np::GetObjectByPinRequest {
            control: control(),
            namespace_id: namespace(),
            pin_id: pin_id.to_vec(),
            object,
            range_start: 0,
            range_end: 0,
        }
    }

    fn head(pin_id: &[u8], object: Option<np::PinnedObject>) -> np::HeadObjectByPinRequest {
        np::HeadObjectByPinRequest {
            control: control(),
            namespace_id: namespace(),
            pin_id: pin_id.to_vec(),
            object,
        }
    }

    fn list(pin_id: &[u8], prefix: &str, limit: u32) -> np::ListObjectsByPinRequest {
        np::ListObjectsByPinRequest {
            control: control(),
            namespace_id: namespace(),
            pin_id: pin_id.to_vec(),
            prefix: prefix.into(),
            limit,
        }
    }

    fn release(pin_id: &[u8]) -> np::ReleaseReadPinRequest {
        np::ReleaseReadPinRequest {
            control: control(),
            namespace_id: namespace(),
            pin_id: pin_id.to_vec(),
        }
    }

    fn make(ttl_ms: Option<u64>) -> np::MakeReadPinRequest {
        np::MakeReadPinRequest {
            control: control(),
            namespace_id: namespace(),
            ttl_ms,
        }
    }

    fn door(there: &There, records: &Records, framed: bool) -> Door {
        let key = SystemMasterKey::new([0; 32], KeyEpoch(1));
        let signing = Arc::new(SigningKeys::new(&key, 60_000));
        let server = ServerImpl::new(Arc::clone(&there.gw) as _, signing)
            .with_recording(Some(records.edge(Surface::Native)));
        let server = Arc::new(server);
        if framed {
            Door::Framed(server)
        } else {
            Door::Grpc(GrpcAdapter::new(server))
        }
    }

    /// @lemma I-V4, I-NG7. A client makes a pin, reads by it and releases it, and there is a
    /// record of each.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_client_reads_by_a_pin() {
        let there = There::new().await;
        let old = there.put("a/1", b"the old one").await;
        there.put("a/2", b"beside").await;
        there.put("b", b"below no a").await;
        for framed in [false, true] {
            let records = Records::new();
            records.reads(true);
            let door = door(&there, &records, framed);
            let old = if framed {
                // The other binding's turn has replaced it.
                there.put("a/1", b"the old one").await
            } else {
                old
            };
            let made = door.make_read_pin(make(Some(30_000))).await.unwrap();
            let pin = made.pin_id;
            assert_eq!(pin.len(), 16);
            assert!(
                (20_000..=30_000).contains(&made.left_ms),
                "{}",
                made.left_ms
            );
            there.put("a/1", b"new").await;

            let value = old.0.to_string();
            let id = kiseki_proto::v1::CompositionId { value };
            let key = Some(np::pinned_object::Key::CompositionId(id.clone()));
            let by_id = Some(np::PinnedObject { key });
            for which in [named("a/1"), by_id] {
                let (content, said) = door.get(get(&pin, which.clone())).await.unwrap();
                assert_eq!((content.as_slice(), said.size), (&b"the old one"[..], 11));
                let told = door.head_object_by_pin(head(&pin, which)).await.unwrap();
                assert_eq!((told.size, told.etag), (11, said.etag));
                assert!(told.last_modified_millis_since_epoch > 0);
            }
            let part = np::GetObjectByPinRequest {
                range_start: 4,
                range_end: 7,
                ..get(&pin, named("a/1"))
            };
            assert_eq!(door.get(part).await.unwrap().0, b"old");

            let listed = |prefix, limit| door.list_objects_by_pin(list(&pin, prefix, limit));
            let all = listed("", 0).await.unwrap().objects;
            let names: Vec<_> = all.iter().map(|o| o.name.as_str()).collect();
            assert_eq!(names, ["a/1", "a/2", "b"]);
            assert_eq!((all[0].composition_id.clone(), all[0].size), (Some(id), 11));
            assert_eq!(listed("a/", 0).await.unwrap().objects.len(), 2);
            assert_eq!(listed("", 1).await.unwrap().objects.len(), 1);

            let missing = door.get(get(&pin, named("c"))).await;
            assert_eq!(missing.unwrap_err(), Code::NotFound);
            // Twice is once.
            door.release_read_pin(release(&pin)).await.unwrap();
            door.release_read_pin(release(&pin)).await.unwrap();
            let over = door.get(get(&pin, named("a/1"))).await;
            assert_eq!(over.unwrap_err(), Code::FailedPrecondition);

            let records = records.take();
            let what: Vec<_> = records.iter().map(|r| r.operation).collect();
            let want = [
                Look, Read, Look, Read, Look, Read, List, List, List, Read, Look, Look, Read,
            ];
            assert_eq!(what, want);
            assert!(records.iter().all(|r| r.namespace == Some(NS)));
            let last = records.last().unwrap();
            assert_ne!(last.outcome, Outcome::Done, "{last:?}");
            assert_eq!((records[1].object, records[1].bytes), (Some(old), 11));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_that_says_nothing_is_refused() {
        let there = There::new().await;
        let records = Records::new();
        for framed in [false, true] {
            let door = door(&there, &records, framed);
            let pin = [7; 16];
            let nameless = Some(np::PinnedObject { key: None });
            for (pin, object) in [
                (&pin[..], None),
                (&pin, nameless),
                (&pin, named("")),
                (&pin[1..], named("a")),
                (&[], named("a")),
            ] {
                let got = door.get(get(pin, object.clone())).await.unwrap_err();
                let told = door.head_object_by_pin(head(pin, object)).await;
                let told = told.unwrap_err();
                assert_eq!([got, told], [Code::InvalidArgument; 2]);
            }
            let short = &pin[1..];
            let listed = door.list_objects_by_pin(list(short, "", 0)).await;
            let released = door.release_read_pin(release(short)).await;
            let refused = [listed.unwrap_err(), released.unwrap_err()];
            assert_eq!(refused, [Code::InvalidArgument; 2]);
            // One that nobody has made.
            let got = door.get(get(&pin, named("a"))).await;
            assert_eq!(got.unwrap_err(), Code::FailedPrecondition);
        }
    }
}
