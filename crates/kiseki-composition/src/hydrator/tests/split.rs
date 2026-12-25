//! ADR-033 §3a: what a node's rows do when the log cuts a shard (`I-L17`).

use super::*;
use kiseki_common::ids::SequenceNumber;

const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(2));
const S: ShardId = ShardId(uuid::Uuid::from_u128(1));
const N: ShardId = ShardId(uuid::Uuid::from_u128(0x51));
const M: ShardId = ShardId(uuid::Uuid::from_u128(0x52));
const LOW: [u8; 32] = [0x10; 32];
const MID: [u8; 32] = [0x80; 32];
const HIGH: [u8; 32] = [0x90; 32];
const END: [u8; 32] = [0xFF; 32];

fn id(n: u128) -> CompositionId {
    CompositionId(uuid::Uuid::from_u128(n))
}

/// Name number `n` of those whose key is in the upper half, or in the lower.
fn name(n: usize, upper: bool) -> String {
    let names = (0..).map(|i| format!("n{i}"));
    let mut fit = names.filter(|name| (key().token(NS, name).0 >= MID) == upper);
    fit.nth(n).unwrap()
}

fn delta(seq: u64, kind: OperationType, key: [u8; 32], payload: Vec<u8>) -> Delta {
    let mut delta = build_delta_at_seq(seq, payload);
    delta.header.operation = kind;
    delta.header.hashed_key = key;
    delta
}

fn create(seq: u64, of: u128, key: [u8; 32]) -> Delta {
    delta(seq, OperationType::Create, key, enc_create(id(of), NS, 1))
}

fn create_named(seq: u64, of: u128, name: &str) -> Delta {
    let payload = enc_file(id(of), name, NameCondition::Any);
    let token = key().token(NS, name).0;
    delta(seq, OperationType::Create, token, payload)
}

fn delete_of(n: u128) -> Vec<u8> {
    encode_composition_delete_payload(id(n))
}

fn update_of(n: u128) -> Vec<u8> {
    encode_composition_update_payload(id(n), 77)
}

fn note(kind: OperationType, seq: u64, child: ShardId, start: [u8; 32]) -> Delta {
    let end = END;
    let note = CutNote { child, start, end };
    delta(seq, kind, start, postcard::to_stdvec(&note).unwrap())
}

fn cut(seq: u64, child: ShardId, start: [u8; 32]) -> Delta {
    note(OperationType::ShardCut, seq, child, start)
}

fn birth(seq: u64, child: ShardId, start: [u8; 32]) -> Delta {
    note(OperationType::ShardBirth, seq, child, start)
}

/// The log of `shard`, which comes from the shards in `born`.
fn log_of(shard: ShardId, born: &[(ShardId, u64)], deltas: Vec<Delta>) -> GapInjectingLog {
    let first = deltas.first().map_or(1, |d| d.header.sequence.0);
    let tip = deltas.last().map_or(0, |d| d.header.sequence.0);
    let mut log = shard_log(deltas, first, tip);
    log.shard_id = shard;
    let born = born.iter().map(|&(of, cut)| Born {
        of,
        cut: SequenceNumber(cut),
    });
    log.born = born.collect();
    log
}

/// The logs that one node has.
fn node(mut logs: Vec<GapInjectingLog>) -> GapInjectingLog {
    let mut first = logs.remove(0);
    if logs.is_empty() {
        // A shard that nothing asks for: other shards are not here.
        logs.push(log_of(ShardId(uuid::Uuid::from_u128(0xEE)), &[], vec![]));
    }
    first.others = logs;
    first
}

fn hydrator(store: &Arc<CompositionStore>, shard: ShardId) -> CompositionHydrator {
    CompositionHydrator::new(Arc::clone(store), shard).with_name_keys(source())
}

fn at(store: &CompositionStore, shard: ShardId) -> u64 {
    let stored = store.with_storage_locked(|s| s.last_applied_seq(shard).unwrap());
    assert_eq!(store.applied(shard).unwrap(), stored, "as it is told");
    stored.0
}

/// The objects whose rows are the shard's.
fn rows(store: &CompositionStore, shard: ShardId) -> Vec<u128> {
    let base = store.with_storage_locked(|s| s.export_shard_base(shard).unwrap());
    base.compositions.iter().map(|c| c.id.0.as_u128()).collect()
}

fn store_on(storage: Box<dyn crate::persistent::CompositionStorage>) -> Arc<CompositionStore> {
    let store = CompositionStore::with_storage(storage);
    add_default_ns(&store);
    Arc::new(store)
}

/// Both backends. The directory goes with the second.
fn stores() -> (tempfile::TempDir, [Arc<CompositionStore>; 2]) {
    let dir = tempfile::tempdir().unwrap();
    let durable = crate::persistent::FjallStorage::open(dir.path()).unwrap();
    let volatile = crate::persistent::MemoryStorage::new();
    let stores = [store_on(Box::new(volatile)), store_on(Box::new(durable))];
    (dir, stores)
}

#[tokio::test]
async fn a_cut_gives_the_rows_of_the_part_and_both_positions() {
    let (_dir, stores) = stores();
    let (low, high) = (name(0, false), name(0, true));
    let rename = enc_change(5, &name(1, false), Some(&name(1, true)));
    let from = key().token(NS, &name(1, false)).0;
    let change = uuid::Uuid::from_u128(0xC6);
    let to_lower = enc_change_as(change, 6, &name(3, true), Some(&name(3, false)));
    let from_upper = key().token(NS, &name(3, true)).0;
    let log = node(vec![log_of(
        S,
        &[],
        vec![
            create(1, 1, LOW),
            create(2, 2, HIGH),
            create_named(3, 3, &low),
            create_named(4, 4, &high),
            create_named(5, 5, &name(1, false)),
            delta(6, OperationType::Rename, from, rename),
            create_named(7, 6, &name(3, true)),
            delta(8, OperationType::Rename, from_upper, to_lower),
            cut(9, N, MID),
            create(10, 8, LOW),
        ],
    )]);
    for store in stores {
        let mut h = hydrator(&store, S);
        assert_eq!(h.poll(&log).await, 8, "what comes before the cut");
        assert_eq!(rows(&store, S), [1, 2, 3, 4, 5, 6]);
        let _ = store.get(id(4)).unwrap();
        assert_eq!(h.poll(&log).await, 1, "the cut alone");
        assert_eq!((at(&store, S), at(&store, N)), (9, 9));
        assert_eq!(rows(&store, S), [1, 3, 6]);
        // 5 goes with the name it has now.
        assert_eq!(rows(&store, N), [2, 4, 5]);
        for (of, key, refs_in) in [
            (3, key().token(NS, &low).0, None),
            // Made under a name of the other half. It stays, so its key must too.
            (6, key().token(NS, &name(3, false)).0, None),
            (4, key().token(NS, &high).0, Some(S)),
            (5, key().token(NS, &name(1, true)).0, Some(S)),
            (2, HIGH, Some(S)),
        ] {
            let row = store.get(id(of)).unwrap();
            assert_eq!((row.hashed_key, row.refs_in), (key, refs_in), "{of}");
        }
        assert_eq!(h.poll(&log).await, 1);
        assert_eq!(rows(&store, S), [1, 3, 6, 8]);
        assert_eq!((at(&store, S), at(&store, N)), (10, 9));
    }
}

#[tokio::test]
async fn a_later_cut_keeps_where_the_references_are_counted() {
    let (_dir, stores) = stores();
    for store in stores {
        let of_s = vec![create(1, 1, HIGH), create(2, 2, HIGH), cut(3, N, MID)];
        let of_n = vec![birth(4, N, MID), create(5, 5, HIGH), cut(6, M, HIGH)];
        let log = node(vec![log_of(S, &[], of_s), log_of(N, &[(S, 3)], of_n)]);
        let (mut s, mut n) = (hydrator(&store, S), hydrator(&store, N));
        while s.poll(&log).await + n.poll(&log).await > 0 {}
        assert_eq!(rows(&store, M), [1, 2, 5]);
        assert_eq!(store.get(id(1)).unwrap().refs_in, Some(S));
        assert_eq!(store.get(id(5)).unwrap().refs_in, Some(N));
    }
}

#[tokio::test]
async fn the_new_shard_waits_for_its_rows_and_goes_on_behind_the_cut() {
    let (_dir, stores) = stores();
    for store in stores {
        let of_s = vec![create(1, 1, HIGH), cut(2, N, MID)];
        let of_n = vec![birth(3, N, MID), create(4, 4, HIGH)];
        let log = node(vec![log_of(S, &[], of_s), log_of(N, &[(S, 2)], of_n)]);
        let mut n = hydrator(&store, N);
        assert_eq!(n.poll(&log).await, 0);
        assert!(!n.halted(), "no gap: the rows are on their way");
        assert_eq!(at(&store, N), 0);
        let mut s = hydrator(&store, S);
        while s.poll(&log).await > 0 {}
        while n.poll(&log).await > 0 || n.last_applied().0 < 4 {}
        assert_eq!(rows(&store, N), [1, 4]);
    }
}

/// Also when the shard that has them is no longer on this node: nothing else
/// says that they are not the only ones.
#[tokio::test]
async fn the_new_shard_waits_while_the_node_has_rows_of_the_old_one() {
    let store = fresh_store_with_default_ns();
    let log = node(vec![log_of(S, &[], vec![create(1, 1, HIGH)])]);
    assert_eq!(hydrator(&store, S).poll(&log).await, 1);
    let log = node(vec![log_of(N, &[(S, 2)], vec![birth(3, N, MID)])]);
    let metrics = crate::metrics::CompositionMetrics::register(&prometheus::Registry::new());
    let metrics = Arc::new(metrics.unwrap());
    let mut n = hydrator(&store, N).with_metrics(Arc::clone(&metrics));
    assert_eq!(n.poll(&log).await, 0);
    assert!(!n.halted());
    let stalled = || metrics.hydrator_stalled.get();
    assert_eq!(stalled(), 0);
    n.waits_since = n.waits_since.unwrap().checked_sub(ROWS_WAIT_ALARM);
    n.poll(&log).await;
    assert_eq!(stalled(), 1, "it says that it waits");
    // The rows come after all.
    let of_s = vec![create(1, 1, HIGH), cut(2, N, MID)];
    let of_n = log_of(N, &[(S, 2)], vec![birth(3, N, MID)]);
    let log = node(vec![log_of(S, &[], of_s), of_n]);
    while hydrator(&store, S).poll(&log).await > 0 {}
    while n.last_applied().0 < 3 {
        n.poll(&log).await;
    }
    assert_eq!(stalled(), 0);
}

/// `M` comes from `N`, which is not here, and that from `S`, which has rows of
/// `M` here.
#[tokio::test]
async fn a_shard_waits_for_every_shard_it_comes_from() {
    let store = fresh_store_with_default_ns();
    let of_m = vec![birth(7, M, HIGH)];
    let of_s = vec![create(1, 1, HIGH), cut(2, N, MID)];
    let log = node(vec![
        log_of(M, &[(S, 2), (N, 6)], of_m),
        log_of(S, &[], of_s),
    ]);
    let mut m = hydrator(&store, M);
    assert_eq!(m.poll(&log).await, 0);
    assert!(!m.halted());
}

/// A node that got the new shard first has newer rows than the old shard's log.
#[tokio::test]
async fn the_old_shard_starts_from_a_base_where_the_new_one_already_is() {
    // As the other nodes have it: 1 was deleted in N, and 2 made.
    let of_s = || vec![create(1, 1, HIGH), create(2, 3, LOW), cut(3, N, MID)];
    let gone = delete_of(1);
    let of_n = vec![
        birth(4, N, MID),
        delta(5, OperationType::Delete, HIGH, gone),
        create(6, 2, HIGH),
    ];
    let of_n = || log_of(N, &[(S, 3)], of_n.clone());
    let donor = fresh_store_with_default_ns();
    let everywhere = node(vec![log_of(S, &[], of_s()), of_n()]);
    let (mut s, mut n) = (hydrator(&donor, S), hydrator(&donor, N));
    while s.poll(&everywhere).await + n.poll(&everywhere).await > 0 {}
    assert_eq!((rows(&donor, S), rows(&donor, N)), (vec![3], vec![2]));

    let (_dir, stores) = stores();
    for store in stores {
        let fetch = || in_process_fetch(Arc::clone(&donor));
        let mut n = hydrator(&store, N).with_base_fetch(fetch());
        let only_n = node(vec![of_n()]);
        assert_eq!(n.poll(&only_n).await, 0);
        assert!(n.halted(), "nothing here has the rows");
        assert!(n.poll(&only_n).await > 0);
        assert_eq!((rows(&store, N), at(&store, N)), (vec![2], 6));
        // I-SF5: N's log does not have the bytes of what was there before it.
        let owed = [N, S].map(|shard| only_n.payloads_owed(shard));
        assert_eq!(owed, [Some(6), None]);

        let mut s = hydrator(&store, S).with_base_fetch(fetch());
        while s.last_applied().0 < 3 {
            s.poll(&everywhere).await;
            assert!(store.get(id(1)).is_err(), "deleted in the new shard");
        }
        assert_eq!((rows(&store, S), rows(&store, N)), (vec![3], vec![2]));
    }
}

/// The base was asked for while the old shard was not here. Now it is, with
/// rows of the new one.
#[tokio::test]
async fn a_halted_shard_whose_rows_are_coming_takes_no_base() {
    let store = fresh_store_with_default_ns();
    let of_n = || log_of(N, &[(S, 2)], vec![birth(3, N, MID)]);
    let fetch: crate::base_transfer::BaseFetchFn =
        Arc::new(|_, _| Box::pin(async { Err("nobody has one".to_owned()) }));
    let mut n = hydrator(&store, N).with_base_fetch(fetch);
    assert_eq!(n.poll(&node(vec![of_n()])).await, 0);
    assert!(n.halted());
    let of_s = vec![create(1, 1, HIGH), cut(2, N, MID)];
    let both = node(vec![log_of(S, &[], of_s), of_n()]);
    let mut s = hydrator(&store, S);
    while s.poll(&both).await > 0 {}
    while n.last_applied().0 < 3 {
        n.poll(&both).await;
    }
    assert!(!n.halted());
    assert_eq!(rows(&store, N), [1]);
}

/// The rows are given, but not known to be durable: the next poll sees to it
/// and does not set the new shard back.
#[tokio::test]
async fn a_cut_whose_sync_failed_is_tried_again() {
    let flag = |on| Arc::new(std::sync::atomic::AtomicBool::new(on));
    let fail_sync = flag(false);
    let store = store_on(Box::new(HaltWriteFails {
        inner: crate::persistent::MemoryStorage::new(),
        fail_halt: flag(false),
        fail_reads: flag(false),
        fail_sync: Arc::clone(&fail_sync),
        gate: None,
    }));
    let of_s = vec![create(1, 1, HIGH), cut(2, N, MID)];
    let of_n = vec![birth(3, N, MID), create(4, 4, HIGH)];
    let log = node(vec![log_of(S, &[], of_s), log_of(N, &[(S, 2)], of_n)]);
    let (mut s, mut n) = (hydrator(&store, S), hydrator(&store, N));
    assert_eq!(s.poll(&log).await, 1);
    fail_sync.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(s.poll(&log).await, 0);
    assert_eq!(s.last_applied().0, 1);
    assert_eq!(n.poll(&log).await, 0, "not before it is durable");
    fail_sync.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(s.poll(&log).await, 1);
    while n.last_applied().0 < 4 {
        n.poll(&log).await;
    }
    assert_eq!((at(&store, S), at(&store, N)), (2, 4));
    assert_eq!(rows(&store, N), [1, 4]);
}

/// In whatever order the shards are drained at the start.
#[tokio::test]
async fn a_rebuild_at_the_start_goes_through_a_split() {
    let of_s = vec![create(1, 1, HIGH), cut(2, N, MID)];
    let of_n = vec![birth(3, N, MID), create(4, 4, HIGH)];
    let log = node(vec![log_of(S, &[], of_s), log_of(N, &[(S, 2)], of_n)]);
    let store = fresh_store_with_default_ns();
    let log: Arc<dyn LogOps + Send + Sync> = Arc::new(log);
    let registry = crate::hydrator_registry::HydratorRegistry::new(Arc::clone(&store), log, None)
        .with_name_keys(source());
    let report = registry.rebuild_blocking(&[N, S]).await;
    assert_eq!(report.halted, []);
    assert_eq!(rows(&store, N), [1, 4]);
}

/// A gateway that read a row before the cut writes its entry behind it. The
/// row is the new shard's by then, and only that one's log changes it.
#[tokio::test]
async fn an_entry_changes_only_rows_of_its_own_shard() {
    let (_dir, stores) = stores();
    // It was made under a lower name, so that is where a gateway sends to.
    let (made, now) = (name(0, false), name(0, true));
    let key_of = |name: &str| key().token(NS, name).0;
    let change = |n: u128| uuid::Uuid::from_u128(0xC0 + n);
    let moved_by = |n, seq, from: &str, to: Option<&str>, file| {
        let kind = to.map_or(OperationType::Delete, |_| OperationType::Rename);
        let payload = enc_change_as(change(n), file, from, to);
        delta(seq, kind, key_of(&made), payload)
    };
    let flush = enc_file(id(9), "", NameCondition::Continues(id(1)));
    let again = enc_file(id(1), &made, NameCondition::Absent);
    let slab = crate::composition::encode_migrate_chunk_locations_payload(
        id(1),
        "cold",
        kiseki_common::SlabId(uuid::Uuid::from_u128(9)),
        &[(0, 0, 1)],
    );
    let mut first = create_named(1, 1, &made);
    first.header.chunk_refs = vec![ChunkRef::without_secret(ChunkId([7; 32]))];
    let entries = vec![
        first,
        moved_by(1, 2, &made, Some(&now), 1),
        create_named(3, 2, &name(2, false)),
        cut(4, N, MID),
        moved_by(2, 5, &now, None, 1),
        moved_by(3, 6, &now, Some(&name(3, false)), 1),
        delta(7, OperationType::Delete, LOW, delete_of(1)),
        delta(8, OperationType::Create, LOW, flush),
        delta(9, OperationType::Create, LOW, again),
        delta(10, OperationType::Update, LOW, update_of(1)),
        delta(11, OperationType::MigrateChunkLocations, LOW, slab),
        // Its own row, to a name that is the other shard's.
        moved_by(4, 12, &name(2, false), Some(&name(5, true)), 2),
        delta(13, OperationType::Delete, LOW, delete_of(2)),
        delta(14, OperationType::Delete, LOW, delete_of(2)),
    ];
    let log = node(vec![log_of(S, &[], entries)]);
    for store in stores {
        let mut s = hydrator(&store, S);
        while s.last_applied().0 < 4 {
            s.poll(&log).await;
        }
        let before = store.get(id(1)).unwrap();
        while s.last_applied().0 < 14 {
            s.poll(&log).await;
        }
        assert_eq!(store.get(id(1)).unwrap(), before);
        assert_eq!((rows(&store, S), rows(&store, N)), (vec![], vec![1]));
        let found = store.lookup_by_name(NS, &now, &key()).unwrap();
        assert_eq!(found, Some(id(1)));
        assert!(store.get(id(9)).is_err());
        let of = |judged| store.hydration().outcome(judged);
        for n in [2, 3, 4] {
            let outcome = of(Judged::Change(change(n)));
            assert_eq!(outcome, Some(Outcome::Elsewhere), "change {n}");
        }
        assert_eq!(of(Judged::Change(id(9).0)), Some(Outcome::Elsewhere));
        assert_eq!(of(Judged::Change(id(1).0)), Some(Outcome::Made));
        let deleted = [7, 13, 14].map(|seq| of(Judged::Entry(S, SequenceNumber(seq))));
        let expected = [Outcome::Elsewhere, Outcome::Made, Outcome::Refused];
        assert_eq!(deleted, expected.map(Some));
    }
}

/// I-SF5: bytes of small objects that are missing here go on being missing for
/// the rows that change shards.
#[tokio::test]
async fn a_cut_hands_on_that_bytes_are_missing() {
    let logs = |with_n: bool| {
        let of_s = vec![create(1, 1, HIGH), cut(2, N, MID)];
        let of_n = with_n.then(|| log_of(N, &[(S, 2)], vec![birth(3, N, MID)]));
        node([log_of(S, &[], of_s)].into_iter().chain(of_n).collect())
    };
    let store = fresh_store_with_default_ns();
    let metrics = crate::metrics::CompositionMetrics::register(&prometheus::Registry::new());
    let metrics = Arc::new(metrics.unwrap());
    let mut s = hydrator(&store, S).with_metrics(Arc::clone(&metrics));
    let without = logs(false);
    without.owed.lock().unwrap().insert(S, 1);
    s.poll(&without).await;
    assert_eq!(s.poll(&without).await, 0, "nobody would ask for them");
    assert_eq!((at(&store, S), at(&store, N)), (1, 0));
    s.waits_since = s.waits_since.unwrap().checked_sub(ROWS_WAIT_ALARM);
    s.poll(&without).await;
    assert_eq!(metrics.hydrator_stalled.get(), 1, "it says that it waits");
    let with = logs(true);
    with.owed.lock().unwrap().insert(S, 1);
    assert_eq!(s.poll(&with).await, 1);
    assert_eq!(with.payloads_owed(N), Some(2));
    assert_eq!(metrics.hydrator_stalled.get(), 0);

    let store = fresh_store_with_default_ns();
    let mut s = hydrator(&store, S);
    let complete = logs(true);
    while s.poll(&complete).await > 0 {}
    assert_eq!(complete.payloads_owed(N), None);
}

/// I-C2: the references go with what the entry removed, on the shard that
/// counts them, and once.
#[tokio::test]
async fn an_entry_says_which_references_went() {
    let file = name(0, true);
    let with_chunk = |mut create: Delta, n: u8| {
        create.header.chunk_refs = vec![ChunkRef::without_secret(ChunkId([n; 32]))];
        create
    };
    let flush = enc_file(id(2), "", NameCondition::Continues(id(1)));
    let change = uuid::Uuid::from_u128(0xC1);
    let unlink = enc_change_as(change, 1, &file, None);
    let of_s = vec![with_chunk(create_named(1, 1, &file), 1), cut(2, N, MID)];
    let of_n = vec![
        birth(3, N, MID),
        with_chunk(delta(4, OperationType::Create, HIGH, flush), 2),
        delta(5, OperationType::Delete, HIGH, delete_of(1)),
        delta(6, OperationType::Delete, HIGH, delete_of(1)),
        // Its sender saw object 1.
        delta(7, OperationType::Delete, HIGH, unlink),
    ];
    let log = node(vec![log_of(S, &[], of_s), log_of(N, &[(S, 2)], of_n)]);
    let (_dir, stores) = stores();
    for store in stores {
        let (mut s, mut n) = (hydrator(&store, S), hydrator(&store, N));
        while n.last_applied().0 < 7 {
            s.poll(&log).await;
            n.poll(&log).await;
        }
        assert_eq!(rows(&store, N), Vec::<u128>::new());
        let taken = |by| {
            let removed = store.hydration().take_removed(by)?;
            Some((removed.chunks[0].0[0], removed.counted_in))
        };
        let entry = |seq| Judged::Entry(N, SequenceNumber(seq));
        assert_eq!(taken(entry(5)), Some((1, S)));
        assert_eq!(taken(entry(5)), None, "once");
        assert_eq!(taken(entry(6)), None);
        assert_eq!(taken(Judged::Change(change)), Some((2, N)));
    }
}

/// That the row was elsewhere never hides what the right shard said.
#[test]
fn elsewhere_replaces_no_other_outcome() {
    let signal = crate::hydration_signal::HydrationSignal::default();
    let change = Judged::Change(uuid::Uuid::from_u128(1));
    for (next, known) in [
        (Outcome::Elsewhere, Outcome::Elsewhere),
        (Outcome::Refused, Outcome::Refused),
        (Outcome::Elsewhere, Outcome::Refused),
        (Outcome::Made, Outcome::Made),
        (Outcome::Refused, Outcome::Made),
    ] {
        signal.note_outcomes([(change, next)]);
        assert_eq!(signal.outcome(change), Some(known));
    }
}

/// What the shard gave away is in its base too: a node that starts from one
/// judges as the others do.
#[tokio::test]
async fn a_base_says_what_the_shard_gave_away() {
    let of_s = vec![create(1, 1, HIGH), create(2, 2, LOW), cut(3, N, MID)];
    let log = node(vec![log_of(S, &[], of_s)]);
    let (_dir, stores) = stores();
    for donor in stores {
        let mut s = hydrator(&donor, S);
        while s.last_applied().0 < 3 {
            s.poll(&log).await;
        }
        let fetch = in_process_fetch(Arc::clone(&donor));
        let base = fetch(S, SequenceNumber(3)).await.unwrap();
        let (_dir, receivers) = self::stores();
        for store in receivers {
            let given = store.with_storage_locked(|s| {
                s.install_shard_base(base.clone(), &[]).unwrap();
                s.given(S).unwrap()
            });
            let part = GivenPart {
                from: S,
                to: N,
                start: MID,
                end: END,
                cut: SequenceNumber(3),
            };
            assert_eq!(given, [part]);
        }
    }
}
