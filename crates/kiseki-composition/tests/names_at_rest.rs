//! `I-L7`: no object name or attribute reaches the composition store's
//! disk in clear, whichever path wrote it, and a store never mistakes a
//! wrong key for an absent object.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::sync::Arc;

use common::name_key::{key, key_from, source, TestSource};
use kiseki_common::ids::{CompositionId, NamespaceId, NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_composition::base_transfer::{
    BaseExportService, PageRequest, PageResponse, TRANSFER_VERSION,
};
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::error::CompositionError;
use kiseki_composition::naming::{NameKey as _, NameKeySource};
use kiseki_composition::persistent::{
    CompositionStorage, FjallStorage, HydrationBatch, MemoryStorage, NameOp, PersistentStoreError,
};
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_composition::{
    describe_object, encode_composition_create_payload, node::NodeCreate, CompositionHydrator,
    CompositionOps, Namespace,
};
use kiseki_log::delta::OperationType;
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::{AppendDeltaRequest, LogOps};
use kiseki_log::MemShardStore;

const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(0x5afe));
const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));
const SHARD: ShardId = ShardId(uuid::Uuid::from_u128(1));
const NAME: &str = "patients/jane-doe/mri-2026.dcm";
const TYPE: &str = "application/x-very-telling-type";

fn with_namespace(store: CompositionStore) -> Arc<CompositionStore> {
    store.add_namespace(Namespace {
        id: NS,
        tenant_id: TENANT,
        shard_id: SHARD,
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });
    Arc::new(store)
}

fn open(dir: &Path) -> Arc<CompositionStore> {
    with_namespace(CompositionStore::with_storage(Box::new(
        FjallStorage::open(dir).unwrap(),
    )))
}

/// A log holding one Create delta per id, each named `<NAME>-<i>`.
async fn log_with_creates(ids: &[CompositionId]) -> MemShardStore {
    let log = MemShardStore::new();
    log.create_shard(SHARD, TENANT, NodeId(1), ShardConfig::default());
    let node = NodeCreate {
        content_type: Some(TYPE.into()),
        ..NodeCreate::default()
    };
    for (i, id) in ids.iter().enumerate() {
        let name = format!("{NAME}-{i}");
        let mut payload = encode_composition_create_payload(*id, NS, 100, Some(&name), &[], None);
        describe_object(
            &mut payload,
            &node,
            &kiseki_composition::rights::RightsNote::default(),
        )
        .unwrap();
        log.append_delta(AppendDeltaRequest {
            shard_id: SHARD,
            tenant_id: TENANT,
            operation: OperationType::Create,
            timestamp: DeltaTimestamp {
                hlc: HybridLogicalClock::zero(NodeId(1)),
                wall: WallTime {
                    millis_since_epoch: 1000,
                    timezone: "UTC".into(),
                },
                quality: ClockQuality::Ntp,
            },
            hashed_key: [3; 32],
            chunk_refs: vec![],
            payload,
            has_inline_data: false,
        })
        .await
        .unwrap();
    }
    log
}

fn files_containing(dir: &Path, needle: &[u8]) -> Vec<std::path::PathBuf> {
    let mut hits = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            hits.extend(files_containing(&path, needle));
        } else if std::fs::read(&path)
            .unwrap()
            .windows(needle.len())
            .any(|w| w == needle)
        {
            hits.push(path);
        }
    }
    hits
}

/// @lemma I-L7. Every way a name gets into the store: a durable create, a
/// bind, an async create that the hydrator makes durable, and a delta from
/// another node. Each stays findable; none is on disk in clear.
#[tokio::test]
async fn no_name_or_attribute_is_on_disk_in_clear() {
    let dir = tempfile::tempdir().unwrap();
    let key = key();
    let (durable, volatile);
    {
        let store = open(dir.path());
        durable = store
            .create_with_name(NS, NAME, None, vec![], 1, &key)
            .unwrap();
        store.set_content_type(durable, TYPE, &key).unwrap();
        let bound = store.create(NS, vec![], 1).unwrap();
        store
            .bind_name(NS, &format!("{NAME}-bound"), bound, &key)
            .unwrap();

        volatile = store
            .create_with_name_volatile(NS, &format!("{NAME}-0"), None, vec![], 100, &key)
            .unwrap();
        let foreign = CompositionId(uuid::Uuid::from_u128(0xf0e1));
        let log = log_with_creates(&[volatile, foreign]).await;
        let mut h = CompositionHydrator::new(Arc::clone(&store), SHARD).with_name_keys(source());
        assert_eq!(h.poll(&log).await, 2);
        assert_eq!(store.pending_len(), 0, "the async create is durable");

        for (suffix, id) in [
            ("", durable),
            ("-bound", bound),
            ("-0", volatile),
            ("-1", foreign),
        ] {
            let name = format!("{NAME}{suffix}");
            assert_eq!(store.lookup_by_name(NS, &name, &key).unwrap(), Some(id));
            assert_eq!(store.name_for(id, &key).unwrap(), Some((NS, name)));
        }
    }

    // The scan can find what is there.
    assert!(
        !files_containing(dir.path(), durable.0.as_bytes()).is_empty(),
        "the scan does not see the store's rows"
    );
    for secret in [NAME, "jane-doe", TYPE] {
        assert_eq!(
            files_containing(dir.path(), secret.as_bytes()),
            Vec::<std::path::PathBuf>::new(),
            "{secret:?} is on disk in clear"
        );
    }

    let store = open(dir.path());
    assert_eq!(store.list_names(NS, None, &key).unwrap().len(), 4);
    for id in [durable, volatile] {
        let ct = store.get(id).unwrap().content_type.unwrap();
        assert_eq!(key.open_attribute(id, &ct).unwrap(), TYPE);
    }
}

/// A key the names were not sealed under (a tenant root that was lost and
/// made again) is refused. Without the check every lookup would miss, and
/// a create would quietly start a second set of names.
#[tokio::test]
async fn a_wrong_key_is_refused_not_answered_with_absent() {
    let dir = tempfile::tempdir().unwrap();
    let id = open(dir.path())
        .create_with_name(NS, NAME, None, vec![], 1, &key())
        .unwrap();

    let store = open(dir.path());
    let other = key_from([0x43; 32]);
    let refused = |r: Result<(), CompositionError>| {
        assert!(
            matches!(r, Err(CompositionError::NameKeyMismatch(ns)) if ns == NS),
            "{r:?}"
        );
    };
    refused(store.lookup_by_name(NS, NAME, &other).map(drop));
    refused(store.list_names(NS, None, &other).map(drop));
    refused(store.unbind_name(NS, NAME, &other).map(drop));
    refused(store.bind_name(NS, "new", id, &other));
    refused(
        store
            .create_with_name(NS, "new", None, vec![], 1, &other)
            .map(drop),
    );
    refused(
        store
            .create_with_name_volatile(NS, "new", None, vec![], 1, &other)
            .map(drop),
    );
    assert_eq!(store.pending_len(), 0);
    assert_eq!(store.count().unwrap(), 1);
    assert_eq!(store.lookup_by_name(NS, NAME, &key()).unwrap(), Some(id));
}

/// A delta whose name cannot be sealed yet waits; it is never applied
/// without its name. A shredded tenant's is skipped for good.
#[tokio::test]
async fn the_hydrator_waits_for_a_name_key_and_skips_a_shredded_tenant() {
    let id = CompositionId(uuid::Uuid::from_u128(0xf0e1));
    let log = log_with_creates(&[id]).await;
    let store = with_namespace(CompositionStore::new());
    let applied = || store.with_storage_locked(|s| s.last_applied_seq(SHARD).unwrap());

    let hydrator = |names: Option<Arc<dyn NameKeySource>>| {
        let h = CompositionHydrator::new(Arc::clone(&store), SHARD);
        match names {
            Some(n) => h.with_name_keys(n),
            None => h,
        }
    };
    let unavailable = Arc::new(TestSource(Some(DeltaCodecError::KeyUnavailable)));
    for names in [None, Some(unavailable as Arc<dyn NameKeySource>)] {
        assert_eq!(hydrator(names).poll(&log).await, 0);
        assert_eq!(applied(), SequenceNumber(0), "advanced past the name");
        assert!(store.get(id).is_err(), "applied without its name");
    }

    let shredded = Arc::new(TestSource(Some(DeltaCodecError::TenantShredded)));
    assert_eq!(hydrator(Some(shredded)).poll(&log).await, 0);
    assert_eq!(applied(), SequenceNumber(1));
    assert!(store.get(id).is_err());
}

/// A shard base moves tokens and sealed names, brings the key check along,
/// and is refused by a store whose names are under another key.
#[tokio::test]
async fn a_shard_base_keeps_names_sealed_and_checks_the_key() {
    let id = CompositionId(uuid::Uuid::from_u128(0xf0e1));
    let log = log_with_creates(&[id]).await;
    let donor = with_namespace(CompositionStore::new());
    let mut h = CompositionHydrator::new(Arc::clone(&donor), SHARD).with_name_keys(source());
    assert_eq!(h.poll(&log).await, 1);

    let ask = |version| {
        let req = PageRequest {
            version,
            session: 0,
            page: 0,
        };
        BaseExportService::new(Arc::clone(&donor))
            .serve(SHARD, &postcard::to_stdvec(&req).unwrap())
            .unwrap()
    };
    let page = ask(TRANSFER_VERSION);
    assert!(!page.windows(NAME.len()).any(|w| w == NAME.as_bytes()));
    assert!(matches!(
        postcard::from_bytes(&ask(TRANSFER_VERSION - 1)).unwrap(),
        PageResponse::Refused(_)
    ));

    let base = donor.with_storage_locked(|s| s.export_shard_base(SHARD).unwrap());
    assert_eq!(base.name_checks, vec![(NS, key().check())]);

    let dir = tempfile::tempdir().unwrap();
    let backends: [Box<dyn CompositionStorage>; 2] = [
        Box::new(MemoryStorage::new()),
        Box::new(FjallStorage::open(dir.path()).unwrap()),
    ];
    for backend in backends {
        backend
            .apply_hydration_batch(HydrationBatch::advance(SHARD, SequenceNumber(0)))
            .unwrap();
        backend.install_shard_base(base.clone(), &[]).unwrap();
        assert_eq!(backend.name_check(NS).unwrap(), Some(key().check()));
        let name = format!("{NAME}-0");
        let store = CompositionStore::with_storage(backend);
        assert_eq!(store.lookup_by_name(NS, &name, &key()).unwrap(), Some(id));
        assert!(store
            .lookup_by_name(NS, &name, &key_from([0x43; 32]))
            .is_err());

        let mut other = base.clone();
        other.name_checks = vec![(NS, key_from([0x43; 32]).check())];
        assert!(matches!(
            store.with_storage_locked(|s| s.install_shard_base(other, &[])),
            Err(PersistentStoreError::NameKeyMismatch(ns)) if ns == NS
        ));
        assert_eq!(store.lookup_by_name(NS, &name, &key()).unwrap(), Some(id));
    }
}

/// What sealing costs a listing: the store opens every name of the
/// namespace, whatever the prefix. Compared with reading the same rows and
/// opening none.
#[test]
#[ignore = "slow: writes and lists 100,000 names; run with --release"]
fn measure_listing_a_hundred_thousand_names() {
    const NAMES: u32 = 100_000;
    let dir = tempfile::tempdir().unwrap();
    let key = key();
    let store = FjallStorage::open(dir.path()).unwrap();
    // One batch, as hydration writes them: a commit per name would measure
    // the disk's sync latency.
    let mut batch = HydrationBatch::advance(SHARD, SequenceNumber(1));
    for i in 0..NAMES {
        let name = format!("dataset/shard-{:03}/part-{i:06}.parquet", i % 512);
        batch.name_ops.push(NameOp::Bind {
            ns: NS,
            name: common::name_key::sealed(NS, &name),
            id: CompositionId(uuid::Uuid::from_u128(u128::from(i) + 1)),
            file: CompositionId(uuid::Uuid::from_u128(u128::from(i) + 1)),
            seq: None,
        });
    }
    store.apply_hydration_batch(batch).unwrap();
    let rows_only = std::time::Instant::now();
    assert_eq!(store.name_list(NS).unwrap().len(), NAMES as usize);
    let rows_only = rows_only.elapsed();
    let comps = CompositionStore::with_storage(Box::new(store));
    let mut opened = Vec::new();
    for prefix in [None, Some("dataset/shard-007/")] {
        let started = std::time::Instant::now();
        let listed = comps.list_names(NS, prefix, &key).unwrap().len();
        opened.push((prefix, listed, started.elapsed()));
    }
    println!("rows alone: {rows_only:?}; opened: {opened:?}");
    // Both open every name; the prefix is applied after.
    assert_eq!(opened[0].1, NAMES as usize);
    assert!(opened[1].1 < 200);
}

/// What asking for the rights costs a read (ADR-059 D7), beside what it did before.
#[tokio::test]
#[ignore = "slow: a measurement; run with --release"]
async fn measure_a_look() {
    use kiseki_composition::rights::JudgedBy;
    const TIMES: u32 = 20_000;
    let dir = tempfile::tempdir().unwrap();
    let key = key();
    let store = open(dir.path());
    let id = CompositionId(uuid::Uuid::from_u128(5));
    let log = log_with_creates(&[id]).await;
    let mut hydrator = CompositionHydrator::new(Arc::clone(&store), SHARD).with_name_keys(source());
    while hydrator.poll(&log).await > 0 {}
    let name = format!("{NAME}-0");
    assert_eq!(store.lookup_by_name(NS, &name, &key).unwrap(), Some(id));
    let shards: Vec<ShardId> = (101..=109)
        .map(|n| ShardId(uuid::Uuid::from_u128(n)))
        .collect();
    for shard in &shards {
        let batch = HydrationBatch::advance(*shard, SequenceNumber(7));
        store
            .with_storage_locked(|s| s.apply_hydration_batch(batch))
            .unwrap();
    }
    let time = |what: &str, call: &dyn Fn()| {
        let began = std::time::Instant::now();
        (0..TIMES).for_each(|_| call());
        println!("{what}: {:?}", began.elapsed() / TIMES);
    };
    let look = |shards: &[ShardId]| {
        let look = store.look(NS, &name, &JudgedBy::default(), shards, &key);
        assert!(look.is_ok());
    };
    time("get", &|| drop(store.get(id)));
    time("lookup_by_name", &|| {
        drop(store.lookup_by_name(NS, &name, &key));
    });
    time("name_for", &|| drop(store.name_for(id, &key)));
    for n in [0, 1, 9] {
        time(&format!("look, {n} shards"), &|| look(&shards[..n]));
    }
}
