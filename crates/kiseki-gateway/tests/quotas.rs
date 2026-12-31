//! `I-T2`: a tenant, and each of its namespaces, has no more than its quota (ADR-025, amendment of
//! 2026-12-30, Q3), over every surface.
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // `apply` is for tests whose log is a spy
mod hydrate;

use kiseki_chunk::store::ChunkStore;
use kiseki_chunk::AsyncChunkOps;
use kiseki_common::ids::{CompositionId, NamespaceId, NodeId, OrgId, ShardId};
use kiseki_common::rights::Requester;
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::namespace::{Namespace, NamespaceSizeBandPools};
use kiseki_composition::HydratorRegistry;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::{
    CapacityTerms, ControlReadIndex, InMemoryGateway, NamespaceCapacity, PartsElsewhere,
    StalenessTerms,
};
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs_ops::{CreateHow, NfsContext};
use kiseki_gateway::ops::{GatewayOps as _, Upload, WriteConditional, WriteRequest};
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::LogOps;
use kiseki_log::MemShardStore;

const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(1));
const BESIDE: NamespaceId = NamespaceId(uuid::Uuid::from_u128(2));
const SHARD: ShardId = ShardId(uuid::Uuid::from_u128(1));
/// Of `BESIDE`.
const SHARD_BESIDE: ShardId = ShardId(uuid::Uuid::from_u128(2));
const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));

/// What the control plane says.
#[derive(Default)]
struct Control(
    Mutex<Terms>,
    /// Writes stop, before they are sealed, for as long as somebody has it.
    Arc<tokio::sync::Mutex<()>>,
);

#[derive(Clone, Default)]
enum Terms {
    #[default]
    NotKnown,
    NoLimit,
    Are(CapacityTerms),
}

#[async_trait::async_trait]
impl ControlReadIndex for Control {
    async fn read_index(&self) -> Result<u64, String> {
        Ok(0)
    }
    fn applied_index(&self) -> u64 {
        0
    }
    async fn staleness_terms(&self, _: NamespaceId, _: OrgId) -> StalenessTerms {
        StalenessTerms::default()
    }
    async fn compresses(&self, _: NamespaceId, _: OrgId) -> bool {
        let _stopped = self.1.lock().await;
        false
    }
    async fn capacity_of(&self, tenant: OrgId) -> Result<Option<Arc<CapacityTerms>>, String> {
        assert_eq!(tenant, TENANT);
        match self.0.lock().unwrap().clone() {
            Terms::NotKnown => Err("new".into()),
            Terms::NoLimit => Ok(None),
            Terms::Are(terms) => Ok(Some(Arc::new(terms))),
        }
    }
}

struct There {
    log: Arc<MemShardStore>,
    chunks: Arc<dyn AsyncChunkOps>,
    control: Arc<Control>,
    gw: Arc<InMemoryGateway>,
}

impl There {
    /// With at most `limit` bytes for the tenant.
    fn with(limit: u64) -> Self {
        let log = Arc::new(MemShardStore::new());
        for shard in [SHARD, SHARD_BESIDE] {
            log.create_shard(shard, TENANT, NodeId(1), ShardConfig::default());
        }
        let there = Self::on(log, kiseki_chunk::arc_async(ChunkStore::new()));
        there.follow(&[SHARD, SHARD_BESIDE]);
        there.set(limit, 0, false);
        there
    }

    /// Another node of the same cluster. It applies nothing yet.
    fn beside(&self) -> Self {
        Self::on(Arc::clone(&self.log), Arc::clone(&self.chunks))
    }

    fn on(log: Arc<MemShardStore>, chunks: Arc<dyn AsyncChunkOps>) -> Self {
        let store = CompositionStore::new();
        let store = store.with_log(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
        for (id, shard_id) in [(NS, SHARD), (BESIDE, SHARD_BESIDE)] {
            store.add_namespace(Namespace {
                id,
                tenant_id: TENANT,
                shard_id,
                read_only: false,
                versioning_enabled: false,
                compliance_tags: Vec::new(),
                tier_policy: Vec::new(),
                size_band_pools: NamespaceSizeBandPools::default(),
                read_staleness_pref_ms: None,
            });
        }
        let key = SystemMasterKey::new([0; 32], KeyEpoch(1));
        let gw = InMemoryGateway::new(store, Arc::clone(&chunks), key)
            .with_tenant_keys(hydrate::tenant_keys());
        // As the server has it. Else nothing asks whether to compress.
        let gw = gw.with_dedup_policy(kiseki_common::tenancy::DedupPolicy::TenantIsolated);
        let control = Arc::new(Control::default());
        gw.set_control_read_index(Arc::clone(&control) as _);
        let gw = Arc::new(gw);
        Self {
            log,
            chunks,
            control,
            gw,
        }
    }

    fn follow(&self, shards: &[ShardId]) {
        let hydrators = HydratorRegistry::new(
            self.gw.compositions_handle(),
            Arc::clone(&self.log) as _,
            None,
        )
        .with_name_keys(hydrate::tenant_keys());
        for shard in shards {
            hydrators.register(*shard);
        }
    }

    /// The limits of the tenant and of `NS`, and whether a hold covers that.
    fn set(&self, limit: u64, of_ns: u64, held: bool) {
        let of = |namespace, limit, held| NamespaceCapacity {
            namespace,
            limit,
            held,
        };
        let namespaces = vec![of(NS, of_ns, held), of(BESIDE, 0, false)];
        *self.control.0.lock().unwrap() = Terms::Are(CapacityTerms { limit, namespaces });
    }

    async fn put(
        &self,
        ns: NamespaceId,
        name: &str,
        len: usize,
    ) -> Result<CompositionId, GatewayError> {
        let mut put = WriteRequest::new(Requester::unidentified(TENANT), ns, vec![7; len]);
        put.name = Some(name.into());
        self.gw.write(put).await.map(|made| made.composition_id)
    }

    /// The store has all that was written.
    async fn applied(&self) {
        let who = Requester::unidentified(TENANT);
        for ns in [NS, BESIDE] {
            self.gw.posix_read_floor(ns).await.unwrap();
            self.gw.list_files(&who, ns).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    fn nfs(&self) -> NfsContext<Arc<InMemoryGateway>> {
        let gateway = NfsGateway::new(Arc::clone(&self.gw));
        NfsContext::new(gateway, Requester::unidentified(TENANT), NS)
    }

    async fn upload(&self, name: &str) -> Upload {
        let who = Requester::unidentified(TENANT);
        self.gw.start_multipart(&who, NS, name).await.unwrap()
    }
}

fn refused<T: std::fmt::Debug>(answer: Result<T, GatewayError>) -> bool {
    match answer {
        Ok(_) => false,
        Err(GatewayError::QuotaExceeded) => true,
        Err(e) => panic!("{e:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_does_not_fit_is_refused() {
    let there = There::with(100);
    assert!(!refused(there.put(NS, "a", 60).await));
    assert!(refused(there.put(BESIDE, "b", 41).await));
    assert!(!refused(there.put(BESIDE, "b", 40).await));
    there.applied().await;
    assert!(refused(there.put(NS, "c", 1).await));
    // A new version needs room beside the old one, which goes then.
    assert!(refused(there.put(NS, "a", 1).await));
    there.set(150, 0, false);
    assert!(!refused(there.put(NS, "a", 50).await));
    there.applied().await;
    there.set(100, 0, false);
    assert!(!refused(there.put(NS, "c", 10).await));

    // Lowered below what is there: nothing comes in, and it can be made less.
    there.applied().await;
    there.set(20, 0, false);
    assert!(refused(there.put(NS, "c", 1).await));
    assert!(!refused(there.put(NS, "c", 0).await));
    there.applied().await;
    let files = there.gw.list(&Requester::unidentified(TENANT), NS).await;
    for (id, _) in files.unwrap() {
        let who = Requester::unidentified(TENANT);
        there.gw.delete(&who, NS, id).await.unwrap();
    }
    there.set(41, 0, false);
    there.applied().await;
    assert!(
        !refused(there.put(NS, "d", 1).await),
        "what is deleted is gone"
    );
}

/// Its own limit, whatever the tenant may have in all.
#[tokio::test(flavor = "multi_thread")]
async fn a_namespace_has_a_limit_of_its_own() {
    let there = There::with(0);
    there.set(0, 10, false);
    assert!(!refused(there.put(NS, "a", 10).await));
    assert!(refused(there.put(NS, "b", 1).await));
    assert!(!refused(there.put(BESIDE, "b", 1000).await));
}

/// What is let in counts before its row is in the store, so no two get the last room.
#[tokio::test(flavor = "multi_thread")]
async fn many_at_once_do_not_get_past_it() {
    let there = Arc::new(There::with(100));
    let puts = (0..20).map(|i| {
        let there = Arc::clone(&there);
        tokio::spawn(async move { refused(there.put(NS, &format!("o{i}"), 20).await) })
    });
    let puts = futures::future::join_all(puts).await;
    let done = puts.into_iter().filter(|r| !r.as_ref().unwrap()).count();
    assert_eq!(done, 5);
}

/// Under a retention hold the old version stays, so it counts, and a new one needs all of its room.
#[tokio::test(flavor = "multi_thread")]
async fn under_a_hold_what_is_replaced_counts() {
    let there = There::with(100);
    there.set(100, 0, true);
    assert!(!refused(there.put(NS, "a", 40).await));
    there.applied().await;
    assert!(!refused(there.put(NS, "a", 40).await));
    there.applied().await;
    assert!(
        refused(there.put(NS, "a", 40).await),
        "120 bytes on the disks"
    );
    there.set(100, 0, false);
    assert!(!refused(there.put(NS, "a", 40).await), "the hold is over");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_parts_of_an_upload_count() {
    let there = There::with(100);
    let part = |upload: &Upload, number, len: usize| {
        let (gw, upload) = (Arc::clone(&there.gw), upload.clone());
        async move { gw.upload_part(&upload, number, &vec![3; len]).await }
    };
    let upload = there.upload("u").await;
    assert!(!refused(part(&upload, 1, 60).await));
    assert!(refused(part(&upload, 2, 41).await));
    assert!(refused(there.put(NS, "a", 41).await));
    // In the place of the first one.
    assert!(!refused(part(&upload, 1, 70).await));
    assert!(refused(there.put(NS, "a", 31).await));
    // What was let in is completed, also after the limit was lowered.
    there.set(10, 0, false);
    let who = Requester::unidentified(TENANT);
    there
        .gw
        .complete_multipart(&upload, Some("u"))
        .await
        .unwrap();
    there.applied().await;
    there.set(100, 0, false);
    assert!(refused(there.put(NS, "a", 31).await));
    assert!(!refused(there.put(NS, "a", 30).await));
    there.applied().await;

    there.set(120, 0, false);
    let upload = there.upload("v").await;
    assert!(!refused(part(&upload, 1, 20).await));
    assert!(refused(there.put(NS, "b", 1).await));
    there.gw.abort_multipart(&upload).await.unwrap();
    assert!(!refused(there.put(NS, "b", 20).await));
    let _ = who;
}

/// A client is told at the WRITE, and what was taken is stored, whatever comes later.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_over_nfs_is_asked_and_its_flush_is_not() {
    let there = There::with(100);
    let nfs = there.nfs();
    let make = |name: &'static str, size| nfs.open_or_create(name, CreateHow::Unchecked { size });
    let file = make("f", None).await.unwrap();
    nfs.buffer_write(&file, 0, &[1; 80]).await.unwrap();
    assert!(refused(nfs.buffer_write(&file, 80, &[2; 21]).await));
    assert!(refused(there.put(NS, "a", 21).await), "it counts already");
    nfs.buffer_write(&file, 70, &[2; 20]).await.unwrap();
    there.set(10, 0, false);
    nfs.commit_writes(&file).await.unwrap();
    there.applied().await;
    let read = nfs.read(&file, 0, 1000).await.unwrap();
    assert_eq!(read.data.len(), 90);

    there.set(100, 0, false);
    assert!(refused(nfs.set_size(&file, 101).await));
    assert!(refused(nfs.write_at(&file, 90, &[3; 11], 2).await));
    nfs.set_size(&file, 100).await.unwrap();
    there.applied().await;
    assert!(refused(make("g", Some(1)).await));
    make("empty", None).await.unwrap();
    // In it, and shorter.
    nfs.write_at(&file, 0, &[4; 100], 2).await.unwrap();
    nfs.set_size(&file, 50).await.unwrap();
    there.applied().await;
    make("h", Some(50)).await.unwrap();
}

/// Each version that a flush stores needs room for the whole file under a hold.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_is_written_to_again_and_again_under_a_hold_counts_each_time() {
    let there = There::with(100);
    there.set(100, 0, true);
    let nfs = there.nfs();
    let how = CreateHow::Unchecked { size: None };
    let file = nfs.open_or_create("f", how).await.unwrap();
    for _ in 0..2 {
        nfs.buffer_write(&file, 0, &[1; 40]).await.unwrap();
        // The same version.
        nfs.buffer_write(&file, 0, &[2; 40]).await.unwrap();
        nfs.commit_writes(&file).await.unwrap();
        there.applied().await;
    }
    assert!(refused(nfs.buffer_write(&file, 0, &[3; 1]).await));
}

/// Before a node refuses it makes sure that it is not behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_behind_catches_up_before_it_refuses() {
    let there = There::with(100);
    let other = there.beside();
    other.follow(&[SHARD, SHARD_BESIDE]);
    other.set(100, 0, false);
    let who = Requester::unidentified(TENANT);
    let id = there.put(NS, "a", 100).await.unwrap();
    other.applied().await;
    // Its rows say that it is full, until it has the delete.
    there.applied().await;
    there.gw.delete(&who, NS, id).await.unwrap();
    assert!(!refused(other.put(NS, "b", 100).await));
}

/// A shard that does not answer holds nobody up for more than a second or so, and the
/// next ones do not wait at all.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_stays_behind_refuses_all_the_same() {
    let there = There::with(100);
    there.put(BESIDE, "a", 10).await.unwrap();
    there.applied().await;
    let other = there.beside();
    other.follow(&[SHARD]);
    other.set(5, 0, false);
    assert!(
        !refused(other.put(NS, "a", 5).await),
        "it does not have the 10"
    );
    let began = std::time::Instant::now();
    assert!(refused(other.put(NS, "b", 6).await));
    let first = began.elapsed();
    assert!(first >= Duration::from_millis(900), "it looked: {first:?}");
    assert!(first < Duration::from_secs(4), "{first:?}");
    let began = std::time::Instant::now();
    assert!(refused(other.put(NS, "b", 6).await));
    assert!(began.elapsed() < Duration::from_millis(500));
}

/// A node that does not know the limits lets nothing grow.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_does_not_know_yet_says_later() {
    let there = There::with(100);
    there.put(NS, "a", 10).await.unwrap();
    there.applied().await;
    *there.control.0.lock().unwrap() = Terms::NotKnown;
    let later = there.put(NS, "b", 1).await.unwrap_err();
    assert!(
        matches!(later, GatewayError::ServiceUnavailable(_)),
        "{later}"
    );
    let file = there.nfs().lookup_by_name("a").await.unwrap().unwrap().0;
    let nfs = there.nfs();
    nfs.write_at(&file, 0, &[1; 10], 2).await.unwrap();
    *there.control.0.lock().unwrap() = Terms::NoLimit;
    there.put(NS, "b", 1_000_000).await.unwrap();
}

/// Parts that other nodes have, as those say.
struct Others(Mutex<Vec<u64>>);

#[async_trait::async_trait]
impl PartsElsewhere for Others {
    fn parts(&self) -> HashMap<NamespaceId, u64> {
        HashMap::from([(NS, self.0.lock().unwrap()[0])])
    }
    async fn ask(&self) {
        let mut said = self.0.lock().unwrap();
        if said.len() > 1 {
            said.remove(0);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn parts_on_other_nodes_count_and_are_asked_for_anew() {
    let there = There::with(100);
    let others = Arc::new(Others(Mutex::new(vec![80, 60, 0])));
    there.gw.set_parts_elsewhere(Arc::clone(&others) as _);
    assert!(!refused(there.put(NS, "a", 20).await));
    assert!(!refused(there.put(NS, "b", 20).await), "60 by now");
    assert!(refused(there.put(NS, "c", 1).await), "asked a moment ago");
}

/// What happens while a request is being judged, the first time that one is.
#[derive(Default)]
struct Meanwhile(Mutex<Option<futures::future::BoxFuture<'static, ()>>>);

#[async_trait::async_trait]
impl PartsElsewhere for Meanwhile {
    fn parts(&self) -> HashMap<NamespaceId, u64> {
        let happens = self.0.lock().unwrap().take();
        if let Some(happens) = happens {
            let here = tokio::runtime::Handle::current();
            tokio::task::block_in_place(|| here.block_on(happens));
        }
        HashMap::new()
    }
    async fn ask(&self) {}
}

impl There {
    fn meanwhile(&self) -> Arc<Meanwhile> {
        let meanwhile = Arc::new(Meanwhile::default());
        self.gw.set_parts_elsewhere(Arc::clone(&meanwhile) as _);
        meanwhile
    }
}

/// Who asks for something that is not so is told that, and not that there is no room.
#[tokio::test(flavor = "multi_thread")]
async fn a_condition_that_does_not_hold_comes_first() {
    let there = There::with(100);
    let made = there.put(NS, "a", 100).await.unwrap();
    there.applied().await;
    let put = |name: &str, only_if| {
        let mut put = WriteRequest::new(Requester::unidentified(TENANT), NS, vec![7; 10]);
        (put.name, put.conditional) = (Some(name.into()), Some(only_if));
        there.gw.write(put)
    };
    let other = WriteConditional::IfMatch(CompositionId(uuid::Uuid::from_u128(9)));
    for only_if in [WriteConditional::IfNoneMatch, other] {
        let answer = put("a", only_if).await.unwrap_err();
        assert!(
            matches!(answer, GatewayError::PreconditionFailed(_)),
            "{answer}"
        );
    }
    assert!(refused(put("a", WriteConditional::IfMatch(made)).await));
    assert!(refused(put("b", WriteConditional::IfNoneMatch).await));
}

/// What was just stored has its room for a moment longer, and so counts twice.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_waits_for_what_is_being_stored() {
    let there = There::with(100);
    let room = there
        .gw
        .compositions_handle()
        .rooms()
        .for_a_write(TENANT, NS);
    room.set(60);
    let stored = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        room.set(0);
    });
    let began = std::time::Instant::now();
    let both = tokio::join!(there.put(NS, "a", 50), there.put(NS, "b", 50));
    assert!(!refused(both.0) && !refused(both.1));
    assert!(began.elapsed() >= Duration::from_millis(250));
    stored.await.unwrap();

    // Not for ever, and not if it would not help.
    let there = There::with(100);
    let room = there
        .gw
        .compositions_handle()
        .rooms()
        .for_a_write(TENANT, NS);
    room.set(60);
    let began = std::time::Instant::now();
    assert!(refused(there.put(NS, "a", 101).await));
    assert!(began.elapsed() < Duration::from_millis(500));
    let began = std::time::Instant::now();
    assert!(refused(there.put(NS, "a", 50).await));
    assert!(began.elapsed() < Duration::from_secs(3));
}

/// A file that somebody else made shorter meanwhile needs the room again that it had.
#[tokio::test(flavor = "multi_thread")]
async fn a_flush_that_is_made_again_is_asked_again() {
    // It ends with a COMMIT, or with a change of the size to what fitted into the version before.
    for by_size in [false, true] {
        made_again_is_asked_again(by_size).await;
    }
}

async fn made_again_is_asked_again(by_size: bool) {
    let there = There::with(100);
    let other = there.beside();
    other.follow(&[SHARD, SHARD_BESIDE]);
    other.set(100, 0, false);
    let (here, elsewhere) = (there.nfs(), other.nfs());
    let how = CreateHow::Unchecked { size: None };
    let file = here.open_or_create("f", how).await.unwrap();
    here.write_at(&file, 0, &[1; 100], 2).await.unwrap();
    for (taken, fits) in [(50, true), (100, false)] {
        there.applied().await;
        // As long as it is, so it needs nothing.
        here.buffer_write(&file, 0, &[2; 50]).await.unwrap();
        other.applied().await;
        let same = elsewhere.lookup_by_name("f").await.unwrap().unwrap().0;
        elsewhere.set_size(&same, 0).await.unwrap();
        other.applied().await;
        assert!(!refused(other.put(BESIDE, &format!("o{taken}"), 50).await));
        let stored = if by_size {
            here.set_size(&file, 50).await
        } else {
            here.commit_writes(&file).await
        };
        assert_eq!(!refused(stored), fits, "{taken}");
    }
}

/// A flush that has to be made again is not stored before the quota let it, whatever ends the
/// request in between.
#[tokio::test(flavor = "multi_thread")]
async fn a_flush_that_nobody_waits_for_any_more_is_asked_all_the_same() {
    for cut_off in [false, true] {
        let there = There::with(100);
        let other = there.beside();
        other.follow(&[SHARD, SHARD_BESIDE]);
        other.set(100, 0, false);
        let (here, elsewhere) = (there.nfs(), other.nfs());
        let how = CreateHow::Unchecked { size: None };
        let file = here.open_or_create("f", how).await.unwrap();
        here.write_at(&file, 0, &[1; 100], 2).await.unwrap();
        there.applied().await;
        here.buffer_write(&file, 0, &[2; 100]).await.unwrap();
        other.applied().await;
        let same = elsewhere.lookup_by_name("f").await.unwrap().unwrap().0;
        elsewhere.set_size(&same, 0).await.unwrap();
        other.applied().await;
        // So it waits when it asks: that could be stored any moment.
        let stored = there
            .gw
            .compositions_handle()
            .rooms()
            .for_a_write(TENANT, BESIDE);
        stored.set(100);
        let flush = here.commit_writes(&file);
        if cut_off {
            let flush = tokio::time::timeout(Duration::from_millis(600), flush);
            flush.await.unwrap_err();
        } else {
            *there.control.0.lock().unwrap() = Terms::NotKnown;
            let later = flush.await.unwrap_err();
            assert!(
                matches!(later, GatewayError::ServiceUnavailable(_)),
                "{later}"
            );
            there.set(100, 0, false);
        }
        assert!(refused(here.commit_writes(&file).await), "{cut_off}");
    }
}

/// A WRITE that was let in beside a flush, and is added when that has to follow another version, is
/// asked for by that one.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_beside_a_flush_that_is_made_again_counts_from_the_other_version() {
    let there = There::with(100);
    let other = there.beside();
    other.follow(&[SHARD, SHARD_BESIDE]);
    other.set(100, 0, false);
    let (here, elsewhere) = (Arc::new(there.nfs()), other.nfs());
    let how = CreateHow::Unchecked { size: None };
    let file = here.open_or_create("f", how).await.unwrap();
    here.write_at(&file, 0, &[1; 60], 2).await.unwrap();
    there.applied().await;
    here.buffer_write(&file, 0, &[2; 60]).await.unwrap();
    other.applied().await;
    let same = elsewhere.lookup_by_name("f").await.unwrap().unwrap().0;
    elsewhere.set_size(&same, 10).await.unwrap();
    there.applied().await;
    // Another one was just stored, and counts twice still, so both the WRITE and the flush wait.
    there.put(BESIDE, "x", 40).await.unwrap();
    there.applied().await;
    let rooms = there.gw.compositions_handle();
    let beside = rooms.rooms().for_a_write(TENANT, BESIDE);
    beside.set(40);
    let writes = tokio::spawn({
        let here = Arc::clone(&here);
        async move { here.buffer_write(&file, 60, &[3; 40]).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let commits = tokio::spawn({
        let here = Arc::clone(&here);
        async move { here.commit_writes(&file).await }
    });
    tokio::time::sleep(Duration::from_millis(400)).await;
    beside.set(0);
    let wrote = writes.await.unwrap();
    let flushed = commits.await.unwrap();
    assert!(refused(wrote), "10 and 40 are there, and it needs 90");
    assert!(!refused(flushed));
    there.applied().await;
    let read = here.read(&file, 0, 1000).await.unwrap();
    assert_eq!(read.data.len(), 60);
    assert!(refused(there.put(NS, "a", 1).await));
}

/// What it was let in with is its own already, and does not count beside what it asks for.
#[tokio::test(flavor = "multi_thread")]
async fn a_flush_that_is_made_again_keeps_its_room() {
    for by_size in [false, true] {
        let there = There::with(100);
        let other = there.beside();
        other.follow(&[SHARD, SHARD_BESIDE]);
        other.set(100, 0, false);
        let (here, elsewhere) = (there.nfs(), other.nfs());
        let how = CreateHow::Unchecked { size: None };
        let file = here.open_or_create("f", how).await.unwrap();
        here.buffer_write(&file, 0, &[1; 60]).await.unwrap();
        other.applied().await;
        let same = elsewhere.lookup_by_name("f").await.unwrap().unwrap().0;
        elsewhere.write_at(&same, 0, &[2; 10], 2).await.unwrap();
        let began = std::time::Instant::now();
        let stored = if by_size {
            here.set_size(&file, 80).await
        } else {
            here.commit_writes(&file).await
        };
        stored.unwrap();
        assert!(began.elapsed() < Duration::from_millis(900), "it waited");
        there.applied().await;
        let (left, more) = if by_size { (20, 21) } else { (40, 41) };
        assert!(refused(there.put(NS, "a", more).await));
        assert!(!refused(there.put(NS, "a", left).await));
    }
}

/// Nobody else gets its room while it is asked for again.
#[tokio::test(flavor = "multi_thread")]
async fn the_room_of_a_flush_is_not_let_to_others_meanwhile() {
    let there = There::with(100);
    let other = there.beside();
    other.follow(&[SHARD, SHARD_BESIDE]);
    let (here, elsewhere) = (there.nfs(), other.nfs());
    *other.control.0.lock().unwrap() = Terms::NoLimit;
    let how = CreateHow::Unchecked { size: None };
    let file = here.open_or_create("f", how).await.unwrap();
    here.buffer_write(&file, 0, &[1; 60]).await.unwrap();
    other.applied().await;
    let same = elsewhere.lookup_by_name("f").await.unwrap().unwrap().0;
    elsewhere.write_at(&same, 0, &[2; 10], 2).await.unwrap();
    let meanwhile = there.meanwhile();
    let (gw, told) = (Arc::clone(&there.gw), Arc::new(Mutex::new(None)));
    let tells = Arc::clone(&told);
    *meanwhile.0.lock().unwrap() = Some(Box::pin(async move {
        let mut put = WriteRequest::new(Requester::unidentified(TENANT), NS, vec![7; 60]);
        put.name = Some("a".into());
        *tells.lock().unwrap() = Some(refused(gw.write(put).await));
    }));
    here.commit_writes(&file).await.unwrap();
    assert_eq!(*told.lock().unwrap(), Some(true));
}

/// What is written beside a flush is of the next version, and has its room.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_beside_a_flush_counts() {
    // The flush is done when the quota is asked, or is on its way for a while longer.
    for longer in [0, 300].map(Duration::from_millis) {
        let there = There::with(100);
        let nfs = Arc::new(there.nfs());
        let how = CreateHow::Unchecked { size: None };
        let file = nfs.open_or_create("f", how).await.unwrap();
        nfs.buffer_write(&file, 0, &[1; 40]).await.unwrap();
        let meanwhile = there.meanwhile();
        let (flushes, control) = (Arc::clone(&nfs), Arc::clone(&there.control));
        *meanwhile.0.lock().unwrap() = Some(Box::pin(async move {
            let stop = Arc::clone(&control.1).lock_owned().await;
            let flush = tokio::spawn(async move { flushes.commit_writes(&file).await });
            let ends = tokio::spawn(async move {
                tokio::time::sleep(longer).await;
                drop(stop);
            });
            if longer.is_zero() {
                ends.await.unwrap();
                flush.await.unwrap().unwrap();
            } else {
                // It has taken along what was written.
                tokio::time::sleep(longer / 3).await;
                assert!(!flush.is_finished());
            }
        }));
        nfs.buffer_write(&file, 40, &[2; 40]).await.unwrap();
        assert!(meanwhile.0.lock().unwrap().is_none());
        there.applied().await;
        assert!(refused(there.put(NS, "a", 21).await), "{longer:?}");
        assert!(!refused(there.put(NS, "a", 20).await), "{longer:?}");
        nfs.commit_writes(&file).await.unwrap();
        let read = nfs.read(&file, 0, 1000).await.unwrap();
        assert_eq!(read.data.len(), 80);
    }
}
