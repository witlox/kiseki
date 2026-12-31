//! The references of a shard that is merged into another one (ADR-034 §2b).

use kiseki_common::ids::ChunkRef;
use kiseki_common::placement_overrides::PlacementOverrides;

use super::split_tests::{
    above, apply, begin, begin_merge, cut, id, left, refused, shard, M, N, S,
};
use super::*;
use crate::counts::{CountsPart, RowKey};
use crate::pins::AskedPin;

const TENANT: [u8; 16] = [7; 16];

fn key(chunk: u8) -> (OrgId, ChunkId) {
    (OrgId(uuid::Uuid::from_bytes(TENANT)), ChunkId([chunk; 32]))
}

/// An object with one reference to `chunk`, which its writer stored on `placement`.
fn object(at: u8, chunk: u8, placement: &[u64]) -> LogCommand {
    LogCommand::ChunkAndDelta {
        tenant_id_bytes: TENANT,
        operation: OperationType::Create.code(),
        hashed_key: [at; 32],
        chunk_refs: vec![ChunkRef::without_secret(ChunkId([chunk; 32]))],
        payload: vec![1; 4],
        has_inline_data: false,
        new_chunks: vec![NewChunkMeta {
            chunk_id: [chunk; 32],
            placement: placement.to_vec(),
            original_len: 9,
        }],
        inline_payloads: Vec::new(),
    }
}

fn give_up(chunk: u8) -> LogCommand {
    LogCommand::DecrementChunkRefcount {
        tenant_id_bytes: TENANT,
        chunk_id: [chunk; 32],
    }
}

fn relocate(chunk: u8, from: u64, to: u64) -> LogCommand {
    LogCommand::RelocateChunkFragment {
        tenant_id_bytes: TENANT,
        chunk_id: [chunk; 32],
        slot: 0,
        from,
        to,
    }
}

const SEAL: LogCommand = LogCommand::SealCounts { number: 5 };
const END: LogCommand = LogCommand::EndSplit { number: 5 };

/// The shard below, all of it cut off: it counts each chunk of `chunks` as often as said.
fn lower(chunks: &[(u8, u64)]) -> ShardSmInner {
    let mut a = shard(S);
    a.range_end = M;
    apply(&mut a, &LogCommand::SetMinAcks { min_acks: 2 });
    for &(chunk, times) in chunks {
        for _ in 0..times {
            apply(&mut a, &object(0x10, chunk, &[1, 2, 3]));
        }
    }
    apply(&mut a, &begin_merge(5));
    let tip = a.tip;
    assert_eq!(apply(&mut a, &cut(5)), LogResponse::Appended(tip + 1));
    a
}

fn joins(a: &ShardSmInner) -> LogCommand {
    LogCommand::JoinWithCounts {
        part: a.splits.child(5).unwrap().clone(),
        leases: GivenLeases::default(),
    }
}

/// The next `most` rows of `a` for `b`, as the leader of `b` sends them.
fn next(a: &ShardSmInner, b: &ShardSmInner, most: usize) -> LogCommand {
    let taking = *b.counts.taking().unwrap();
    let mut rows = a.rows_to_give(taking.after).unwrap();
    let last = rows.len() <= most;
    rows.truncate(most);
    let part = CountsPart {
        from: taking.from,
        after: taking.after,
        rows,
        last,
    };
    LogCommand::TakeCounts { part }
}

fn count(s: &ShardSmInner, chunk: u8) -> Option<u64> {
    s.cluster_chunk_state.get(&key(chunk)).map(|r| r.refcount)
}

/// I-C2: a reference is given up once, in the log that counts it. A shard whose rows are being
/// read gives up none, and neither does it once the other one counts.
#[test]
fn a_sealed_shard_changes_no_count() {
    let mut a = lower(&[(1, 2)]);
    assert_eq!(
        apply(&mut a, &give_up(1)),
        LogResponse::DecrementOutcome(false)
    );
    assert!(a.rows_to_give(None).is_none(), "it can still change");
    assert_eq!(apply(&mut a, &SEAL), LogResponse::Ok);
    let more = LogCommand::IncrementChunkRefcount {
        tenant_id_bytes: TENANT,
        chunk_id: [1; 32],
    };
    for change in [give_up(1), more, relocate(1, 1, 5)] {
        assert_eq!(
            apply(&mut a, &change),
            LogResponse::CountsElsewhere,
            "{change}"
        );
    }
    assert_eq!(count(&a, 1), Some(1));
    assert_eq!(a.cluster_chunk_state[&key(1)].placement, [1, 2, 3]);
    assert_eq!(a.counts.gone_to(), None);
    assert_eq!(apply(&mut a, &END), LogResponse::Ok);
    assert_eq!(a.counts.gone_to(), Some(id(N)));
    assert_eq!(apply(&mut a, &give_up(1)), LogResponse::CountsElsewhere);
}

/// Only a merge that is cut takes the rows away: a split leaves them, and one that is not cut can
/// be taken back.
#[test]
fn only_a_merge_that_is_cut_is_sealed() {
    let mut split = shard(S);
    apply(&mut split, &begin(5));
    refused(&mut split, &SEAL);
    apply(&mut split, &cut(5));
    refused(&mut split, &SEAL);
    let mut early = shard(S);
    early.range_end = M;
    refused(&mut early, &SEAL);
    apply(&mut early, &begin_merge(5));
    refused(&mut early, &SEAL);
    apply(&mut early, &cut(5));
    refused(&mut early, &LogCommand::SealCounts { number: 4 });
    assert!(!early.counts.sealed());
}

/// The upper shard counts what both counted, in the order of the keys and each part once.
#[test]
fn the_upper_shard_takes_each_count_once() {
    let mut a = lower(&[(3, 1), (1, 2), (2, 1), (4, 1), (6, 1)]);
    apply(&mut a, &give_up(6));
    let mut b = above(25);
    apply(&mut b, &object(0x90, 2, &[4, 5, 6]));
    apply(&mut b, &object(0x91, 3, &[4, 5, 6]));
    apply(&mut b, &give_up(3));
    assert!(matches!(
        apply(&mut b, &joins(&a)),
        LogResponse::Appended(_)
    ));
    apply(&mut a, &SEAL);

    let first = next(&a, &b, 2);
    assert_eq!(apply(&mut b, &first), LogResponse::Ok);
    let after = |b: &ShardSmInner| b.counts.taking().unwrap().after;
    let row = |chunk: u8| -> RowKey { (TENANT, [chunk; 32]) };
    assert_eq!(after(&b), Some(row(2)));
    // The leader sends it again, or a new one that had seen less.
    refused(&mut b, &first);
    let counts = |b: &ShardSmInner| [1, 2, 3, 4, 6].map(|chunk| count(b, chunk));
    assert_eq!(counts(&b), [Some(2), Some(2), Some(0), None, None]);
    let rest = next(&a, &b, 2);
    assert_eq!(apply(&mut b, &rest), LogResponse::Ok);
    assert!(b.counts.taking().is_none());
    assert_eq!(counts(&b), [Some(2), Some(2), Some(1), Some(1), None]);
    refused(&mut b, &rest);

    let place = |chunk: u8| b.cluster_chunk_state[&key(chunk)].placement.clone();
    assert_eq!(place(2), [4, 5, 6], "where its own objects have it");
    assert_eq!(place(3), [1, 2, 3], "what a dead row says may be gone");
    assert!(!b.cluster_chunk_state[&key(3)].tombstoned);
}

/// A shard without rows says so, or the merge would never end.
#[test]
fn a_shard_without_rows_is_taken_with_an_empty_part() {
    let mut a = lower(&[]);
    let mut b = above(25);
    apply(&mut b, &joins(&a));
    apply(&mut a, &SEAL);
    let nothing = |last| LogCommand::TakeCounts {
        part: CountsPart {
            from: id(S),
            after: None,
            rows: Vec::new(),
            last,
        },
    };
    refused(&mut b, &nothing(false));
    assert_eq!(apply(&mut b, &nothing(true)), LogResponse::Ok);
    assert!(b.counts.taking().is_none());
    refused(&mut b, &nothing(true));
}

/// Until the last part the upper shard neither splits nor merges, or a chunk that is still in use
/// could be counted by nobody.
#[test]
fn a_shard_that_is_taking_counts_begins_nothing() {
    let mut a = lower(&[(1, 1), (2, 1)]);
    let mut b = above(25);
    apply(&mut b, &joins(&a));
    apply(&mut a, &SEAL);
    let split = |number| LogCommand::BeginSplit {
        number,
        child: id(98),
        midpoint: M,
    };
    let merge = LogCommand::BeginMerge {
        number: 9,
        into: id(98),
    };
    for last in [false, true] {
        refused(&mut b, &split(9));
        refused(&mut b, &merge);
        assert!(b.counts.taking().is_some());
        let part = next(&a, &b, 1);
        assert_eq!(apply(&mut b, &part), LogResponse::Ok);
        assert_eq!(b.counts.taking().is_none(), last);
    }
    assert_eq!(apply(&mut b, &split(9)), LogResponse::Ok);
}

/// Another shard that is merged into the same one waits its turn. What the first one gave would
/// have no end.
#[test]
fn counts_are_taken_of_one_shard_at_a_time() {
    let a = lower(&[(1, 1)]);
    let mut b = above(25);
    apply(&mut b, &joins(&a));
    let mut other = a.splits.child(5).unwrap().clone();
    other.born.last_mut().unwrap().of = id(97);
    (other.start, other.end) = ([0; 32], b.range_start);
    let leases = GivenLeases::default();
    refused(
        &mut b,
        &LogCommand::JoinWithCounts {
            part: other,
            leases,
        },
    );
    assert_eq!(b.counts.taking().unwrap().from, id(S));
    // The same join again is no new beginning.
    assert_eq!(apply(&mut b, &joins(&a)), LogResponse::Ok);
}

/// A merge of the older kind leaves the counts where they are.
#[test]
fn a_merge_without_a_seal_leaves_the_counts() {
    let mut a = lower(&[(1, 1)]);
    let mut b = above(25);
    let part = a.splits.child(5).unwrap().clone();
    apply(&mut b, &LogCommand::Join { part });
    assert!(b.counts.taking().is_none());
    assert_eq!(apply(&mut a, &END), LogResponse::Ok);
    assert_eq!((count(&a, 1), a.counts.gone_to()), (Some(1), None));
    assert_eq!(
        apply(&mut a, &give_up(1)),
        LogResponse::DecrementOutcome(true)
    );
}

/// The end takes the living rows away, and leaves what a read pin still needs. That can move, or
/// a node could not leave.
#[test]
fn the_end_leaves_only_what_a_pin_keeps() {
    let mut a = left();
    // A pin keeps what is dropped at a later index than its own.
    let mut index = 9;
    let mut apply = |a: &mut ShardSmInner, cmd: &LogCommand| {
        index += 1;
        a.apply_command(cmd, index)
    };
    for chunk in [1, 2] {
        let row = ClusterChunkStateEntry {
            refcount: 1,
            placement: vec![1, 2, 3],
            ..ClusterChunkStateEntry::default()
        };
        a.cluster_chunk_state.insert(key(chunk), row);
    }
    let places = Arc::new(PlacementOverrides::beside(|_| vec![7, 8, 9]));
    a.attach_placement_overrides(Arc::clone(&places));
    let pin = |of: u128| LogCommand::MakePins {
        asked: vec![AskedPin {
            tenant: key(1).0,
            id: uuid::Uuid::from_u128(of),
            namespace: kiseki_common::ids::NamespaceId(uuid::Uuid::from_u128(1)),
            ttl_ms: 60_000,
        }],
    };
    assert!(matches!(apply(&mut a, &pin(1)), LogResponse::Pinned(made) if made[0].is_some()));
    apply(&mut a, &give_up(1));
    apply(&mut a, &SEAL);
    // It is still open to a pin: its rows are here.
    assert!(matches!(apply(&mut a, &pin(2)), LogResponse::Pinned(_)));
    apply(&mut a, &END);
    assert_eq!(a.needed_chunks(), [ChunkId([1; 32])]);
    assert_eq!(count(&a, 2), None);
    assert_eq!(places.get(&ChunkId([1; 32])), Some(vec![1, 2, 3]));
    assert_eq!(places.get(&ChunkId([2; 32])), None);
    assert_eq!(apply(&mut a, &pin(3)), LogResponse::CountsElsewhere);
    let moved = apply(&mut a, &relocate(1, 1, 5));
    assert_eq!(moved, LogResponse::DecrementOutcome(true));
}

/// A node that comes later, or starts again, knows it from the snapshot.
#[tokio::test]
async fn a_snapshot_says_who_counts() {
    let mut a = lower(&[(1, 1), (2, 1)]);
    let mut b = above(25);
    apply(&mut b, &joins(&a));
    apply(&mut a, &SEAL);
    let part = next(&a, &b, 1);
    apply(&mut b, &part);
    let half = again(&b).await;
    assert_eq!(half.counts, b.counts);
    assert!(half.counts.taking().unwrap().after.is_some());
    assert!(again(&a).await.counts.sealed());
    apply(&mut a, &END);
    assert_eq!(again(&a).await.counts.gone_to(), Some(id(N)));
}

/// What a node has that installs a snapshot of `s`.
async fn again(s: &ShardSmInner) -> ShardSmInner {
    let data = s.snapshot_bytes().unwrap();
    let mut machine = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(shard(0))));
    let meta = SnapshotMetaOf::<C>::default();
    let installed = machine.install_snapshot(&meta, Cursor::new(data)).await;
    installed.unwrap();
    let inner = Arc::clone(&machine.inner);
    drop(machine);
    Arc::try_unwrap(inner).ok().unwrap().into_inner()
}
