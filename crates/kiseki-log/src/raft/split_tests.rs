//! The entries of a split in the shard's log (ADR-033 §3a, `I-L17`).

use openraft::Membership;

use super::*;
use crate::intent::test_intent;
use crate::shard::ShardState;

pub(super) const S: u128 = 0x51;
pub(super) const N: u128 = 0x52;
pub(super) const M: [u8; 32] = [0x80; 32];
const END: [u8; 32] = [0xff; 32];
/// Log index of the membership in these tests.
const MEMBERS: u64 = 3;

pub(super) fn id(n: u128) -> ShardId {
    ShardId(uuid::Uuid::from_u128(n))
}

pub(super) fn shard(n: u128) -> ShardSmInner {
    let mut inner = ShardSmInner::new(id(n), OrgId(uuid::Uuid::from_u128(7)));
    inner.last_membership = StoredMembership::new(
        Some(openraft::testing::log_id::<C>(1, 1, MEMBERS)),
        Membership::new_with_defaults(vec![[1, 2, 3].into()], []),
    );
    inner
}

pub(super) fn apply(inner: &mut ShardSmInner, cmd: &LogCommand) -> LogResponse {
    inner.apply_command(cmd, 9)
}

pub(super) fn begin(number: u64) -> LogCommand {
    LogCommand::BeginSplit {
        number,
        child: id(N),
        midpoint: M,
    }
}

pub(super) fn cut(number: u64) -> LogCommand {
    LogCommand::CutSplit {
        number,
        membership_index: MEMBERS,
    }
}

fn append(key: u8) -> LogCommand {
    LogCommand::AppendDelta {
        tenant_id_bytes: [7; 16],
        operation: OperationType::Create.code(),
        hashed_key: [key; 32],
        chunk_refs: vec![],
        payload: vec![1; 4],
        has_inline_data: false,
    }
}

fn incorporate(key: u8, ms: u64) -> LogCommand {
    LogCommand::IncorporateIntents {
        items: vec![IncorporateItem {
            hashed_key: [key; 32],
            ..crate::committer_pipeline::intent_to_item(&test_intent(ms))
        }],
    }
}

fn once(key: u8, ms: u64) -> LogCommand {
    let LogCommand::IncorporateIntents { mut items } = incorporate(key, ms) else {
        unreachable!()
    };
    LogCommand::Once {
        item: items.remove(0),
    }
}

fn settle(ms: u64) -> LogCommand {
    LogCommand::SettleFloor {
        floor: test_intent(ms).perspective_seq.0,
        membership_index: MEMBERS,
    }
}

/// A shard with two entries, whose split 5 has begun.
fn begun() -> ShardSmInner {
    let mut s = shard(S);
    apply(&mut s, &LogCommand::SetMinAcks { min_acks: 2 });
    apply(&mut s, &incorporate(0x10, 20));
    apply(&mut s, &incorporate(0x90, 30));
    assert_eq!(apply(&mut s, &settle(20)), LogResponse::Ok);
    assert_eq!(apply(&mut s, &begin(5)), LogResponse::Ok);
    s
}

fn after_cut() -> ShardSmInner {
    let mut s = begun();
    assert_eq!(apply(&mut s, &cut(5)), LogResponse::Appended(3));
    s
}

/// What a command must leave alone when it is refused.
fn seen(s: &ShardSmInner) -> (u64, usize, ShardState, [u8; 32], Splits) {
    (
        s.tip,
        s.deltas.len(),
        s.state,
        s.range_end,
        s.splits.clone(),
    )
}

#[track_caller]
pub(super) fn refused(s: &mut ShardSmInner, cmd: &LogCommand) {
    let before = seen(s);
    assert_eq!(apply(s, cmd), LogResponse::SplitForbids, "{cmd}");
    assert_eq!(seen(s), before, "{cmd}");
}

#[test]
fn a_cut_gives_the_upper_half_away_in_one_step() {
    let mut s = begun();
    assert_eq!(s.state, ShardState::Splitting);
    // Until then the shard has its whole range.
    assert_eq!(apply(&mut s, &append(0xa0)), LogResponse::Appended(3));
    assert_eq!(apply(&mut s, &cut(5)), LogResponse::Appended(4));
    assert_eq!((s.range_start, s.range_end), ([0; 32], M));
    let child = s.splits.child(5).unwrap();
    assert_eq!((child.start, child.end), (M, END));
    assert_eq!((child.cut.0, child.shard), (4, id(N)));
    assert_eq!(
        (&child.settled, child.min_acks),
        (&s.settled.clone(), Some(2))
    );

    let delta = s.deltas.last().unwrap();
    assert_eq!(delta.header.operation, OperationType::ShardCut);
    let note: CutNote = postcard::from_bytes(&delta.payload.ciphertext).unwrap();
    assert_eq!((note.child, note.start, note.end), (id(N), M, END));

    assert_eq!(apply(&mut s, &append(0xa0)), LogResponse::OutOfRange);
    assert_eq!(apply(&mut s, &append(0x20)), LogResponse::Appended(5));
    refused(&mut s, &cut(5));
    assert_eq!(
        apply(&mut s, &LogCommand::EndSplit { number: 5 }),
        LogResponse::Ok
    );
    assert_eq!(s.state, ShardState::Healthy);
    assert!(s.splits.gave_away(&[0xa0; 32]));
}

/// The leader counted the voters that stopped taking intents for the upper
/// half. Under another membership another voter may have taken one.
#[test]
fn a_cut_under_another_membership_changes_nothing() {
    let mut s = begun();
    refused(
        &mut s,
        &LogCommand::CutSplit {
            number: 5,
            membership_index: MEMBERS - 1,
        },
    );
    refused(&mut s, &cut(4));
    refused(&mut shard(S), &cut(5));
}

#[test]
fn a_split_begins_only_in_a_healthy_shard_and_with_a_new_number() {
    refused(&mut begun(), &begin(6));
    let mut s = shard(S);
    for midpoint in [[0; 32], END] {
        let cmd = LogCommand::BeginSplit {
            number: 5,
            child: id(N),
            midpoint,
        };
        refused(&mut s, &cmd);
    }
    // What `split_shard` sets today, with no begin.
    s.state = ShardState::Splitting;
    refused(&mut s, &begin(5));

    // An abort that comes before the begin rules it out too.
    let mut s = shard(S);
    let abort = LogCommand::AbortSplit { number: 5 };
    assert_eq!(apply(&mut s, &abort), LogResponse::Ok);
    refused(&mut s, &begin(5));
    assert_eq!(apply(&mut s, &begin(6)), LogResponse::Ok);
    // One that comes again does not take the next split back.
    assert_eq!(apply(&mut s, &abort), LogResponse::Ok);
    assert_eq!(s.state, ShardState::Splitting);
    assert_eq!(s.splits.begun().unwrap().number, 6);
}

#[test]
fn an_abort_takes_a_split_back_only_before_its_cut() {
    let abort = LogCommand::AbortSplit { number: 5 };
    let mut s = begun();
    assert_eq!(apply(&mut s, &abort), LogResponse::Ok);
    assert_eq!((s.state, s.splits.begun()), (ShardState::Healthy, None));
    refused(&mut s, &cut(5));
    refused(&mut after_cut(), &abort);
}

#[test]
fn nothing_else_ends_a_split_or_moves_the_range() {
    let state = |s: ShardState| LogCommand::SetShardState { state: s.as_u8() };
    let range = |range_end| LogCommand::UpdateShardRange {
        range_start: [0; 32],
        range_end,
    };
    let part = after_cut().splits.child(5).unwrap().clone();
    let mut born = shard(N);
    apply(&mut born, &LogCommand::Birth { part });
    refused(&mut born, &range(END));
    for mut s in [begun(), after_cut()] {
        refused(&mut s, &state(ShardState::Healthy));
        refused(&mut s, &range([0x40; 32]));
    }
    refused(&mut begun(), &LogCommand::EndSplit { number: 5 });
    // The shard never has again what it gave away, nor gives more away like
    // this.
    let mut s = after_cut();
    apply(&mut s, &LogCommand::EndSplit { number: 5 });
    refused(&mut s, &range(END));
    refused(&mut s, &range([0x40; 32]));
}

/// Nobody was told that such an intent is stored: the voters had stopped
/// taking it before the cut. The floor must not wait for it either.
#[test]
fn an_intent_for_the_part_given_away_is_settled_and_not_stored() {
    let mut s = after_cut();
    let batch = LogCommand::IncorporateIntents {
        items: [(0x11, 40), (0xa0, 41), (0x12, 42)]
            .map(|(key, ms)| IncorporateItem {
                hashed_key: [key; 32],
                ..crate::committer_pipeline::intent_to_item(&test_intent(ms))
            })
            .to_vec(),
    };
    assert_eq!(apply(&mut s, &batch), LogResponse::Appended(5));
    assert!(s.settled.covers(test_intent(41).perspective_seq));
    let keys: Vec<u8> = s.deltas.iter().map(|d| d.header.hashed_key[0]).collect();
    assert_eq!(keys, [0x10, 0x90, 0x80, 0x11, 0x12]);

    // An entry about a namespace is not judged by its key.
    let mut of_namespace = incorporate(0xa0, 43);
    if let LogCommand::IncorporateIntents { items } = &mut of_namespace {
        items[0].operation = OperationType::NamespaceCreate.code();
    }
    assert_eq!(apply(&mut s, &of_namespace), LogResponse::Appended(6));
}

#[test]
fn the_new_shard_goes_on_where_the_other_was_cut() {
    let s = after_cut();
    let part = s.splits.child(5).unwrap().clone();
    let birth = LogCommand::Birth { part };
    let mut n = shard(N);
    n.unborn = true;
    // What came before the birth would be lost in it.
    for early in [
        LogCommand::SetMinAcks { min_acks: 1 },
        settle(90),
        append(0xa0),
        incorporate(0xa0, 50),
    ] {
        refused(&mut n, &early);
    }
    assert_eq!(apply(&mut n, &birth), LogResponse::Appended(4));
    assert_eq!((n.range_start, n.range_end), (M, END));
    assert_eq!((&n.settled, n.min_acks), (&s.settled, Some(2)));
    assert_eq!(n.deltas[0].header.operation, OperationType::ShardBirth);

    // Copies of intents that the other shard took, below its floor and above.
    for ms in [20, 30] {
        assert_eq!(
            apply(&mut n, &incorporate(0x90, ms)),
            LogResponse::Appended(4)
        );
    }
    assert_eq!(
        apply(&mut n, &incorporate(0x90, 31)),
        LogResponse::Appended(5)
    );
    // A second leader's birth.
    assert_eq!(apply(&mut n, &birth), LogResponse::Ok);
    assert_eq!((n.tip, n.deltas.len()), (5, 2));

    // A node that joins later does not know that the shard was unborn.
    let mut late = shard(N);
    assert_eq!(apply(&mut late, &birth), LogResponse::Appended(4));
    assert_eq!(late.range_start, M);
}

/// The end drops what a birth has to know, so none may come after it.
#[test]
fn a_shard_is_born_only_before_its_split_is_over() {
    let mut s = after_cut();
    assert_eq!(s.splits.to_be_born(id(N)), s.splits.child(5));
    assert_eq!(s.splits.to_be_born(id(99)), None);
    assert_eq!(
        apply(&mut s, &LogCommand::EndSplit { number: 5 }),
        LogResponse::Ok
    );
    assert!(s.splits.child(5).is_some());
    assert_eq!(s.splits.to_be_born(id(N)), None);
}

#[tokio::test]
async fn a_snapshot_has_the_splits() {
    async fn through_a_snapshot(from: ShardSmInner) -> ShardSmInner {
        let machine = |i| ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(i)));
        let image = machine(from).build_snapshot().await.unwrap();
        let mut to = machine(shard(S));
        to.install_snapshot(&image.meta, image.snapshot)
            .await
            .unwrap();
        Arc::into_inner(to.inner).unwrap().into_inner()
    }
    let s = through_a_snapshot(after_cut()).await;
    assert_eq!(s.splits, after_cut().splits);
    assert!(s.splits.gave_away(&[0xa0; 32]));
    let mut n = shard(N);
    n.unborn = true;
    assert!(through_a_snapshot(n).await.unborn);
}

pub(super) fn begin_merge(number: u64) -> LogCommand {
    LogCommand::BeginMerge {
        number,
        into: id(N),
    }
}

/// The shard above `S`, with one entry, and its floor at `floor`.
pub(super) fn above(floor: u64) -> ShardSmInner {
    let mut n = shard(N);
    n.range_start = M;
    apply(&mut n, &LogCommand::SetMinAcks { min_acks: 1 });
    apply(&mut n, &incorporate(0x90, 15));
    apply(&mut n, &settle(floor));
    n
}

/// `S` as the shard below, with two entries, and all of it cut off.
pub(super) fn left() -> ShardSmInner {
    let mut s = shard(S);
    s.range_end = M;
    apply(&mut s, &LogCommand::SetMinAcks { min_acks: 2 });
    apply(&mut s, &incorporate(0x10, 20));
    apply(&mut s, &incorporate(0x11, 30));
    apply(&mut s, &settle(20));
    assert_eq!(apply(&mut s, &begin_merge(5)), LogResponse::Ok);
    assert_eq!(apply(&mut s, &cut(5)), LogResponse::Appended(3));
    s
}

fn join(from: &ShardSmInner) -> LogCommand {
    let part = from.splits.child(5).unwrap().clone();
    LogCommand::Join { part }
}

/// I-L14: a merge gives the whole range away, and the shard takes no key more.
#[test]
fn a_merge_leaves_the_lower_shard_without_a_key() {
    let mut s = left();
    let last = s.deltas.last().unwrap();
    assert_eq!(last.header.operation, OperationType::ShardLeave);
    let part = s.splits.child(5).unwrap();
    assert_eq!((part.start, part.end), ([0; 32], M));
    assert!(part.born[0].whole);
    for key in [0, 0x10, 0x7f, 0x80, 0xff] {
        let answer = apply(&mut s, &append(key));
        assert_eq!(answer, LogResponse::OutOfRange, "{key}");
    }
    // The other shard has not everything yet. A split's has at the cut.
    assert!(s.splits.holds_members());
    assert!(!after_cut().splits.holds_members());
    // Nothing is left to give.
    apply(&mut s, &LogCommand::EndSplit { number: 5 });
    assert!(!s.splits.holds_members());
    refused(&mut s, &begin_merge(6));
}

/// The voters stop for every key, also the first one.
#[test]
fn a_merge_stops_the_voters_for_the_whole_range() {
    let mut s = shard(S);
    (s.range_start, s.range_end) = ([0x10; 32], M);
    refused(&mut s, &begin(5)); // M is not inside.
    let into_itself = LogCommand::BeginMerge {
        number: 5,
        into: id(S),
    };
    refused(&mut s, &into_itself);
    apply(&mut s, &begin_merge(5));
    assert_eq!(s.for_voter().to_cut.unwrap().from, [0x10; 32]);
    apply(&mut s, &LogCommand::AbortSplit { number: 5 });
    assert_eq!(apply(&mut s, &append(0x10)), LogResponse::Appended(1));
}

/// I-L14, I-L16: the upper shard has the whole range from the join on, and
/// takes no intent that the lower one's log has.
#[test]
fn a_join_takes_the_range_and_what_is_settled() {
    let s = left();
    let mut n = above(25);
    // The merge is decided: maintenance does not leave the range without a shard.
    apply(&mut n, &LogCommand::SetMaintenance { enabled: true });
    assert_eq!(apply(&mut n, &join(&s)), LogResponse::Appended(2));
    apply(&mut n, &LogCommand::SetMaintenance { enabled: false });
    assert_eq!((n.range_start, n.range_end), ([0; 32], END));
    assert_eq!(n.min_acks, Some(2));
    let note = JoinNote::of(n.deltas.last().unwrap()).unwrap();
    assert_eq!((note.from, note.cut.0), (id(S), 3));
    let line = |b: &Born| (b.of, b.cut.0, b.at.0, b.whole);
    assert_eq!(
        n.born.iter().map(line).collect::<Vec<_>>(),
        [(id(S), 3, 2, true)]
    );
    // Below the floor, above it, and new.
    for (ms, tip) in [(20, 2), (30, 2), (31, 3)] {
        let answer = apply(&mut n, &incorporate(0x10, ms));
        assert_eq!(answer, LogResponse::Appended(tip), "{ms}");
    }
    assert_eq!(apply(&mut n, &join(&s)), LogResponse::Ok, "once");
    assert_eq!((n.tip, n.born.len()), (3, 1));
}

/// What the lower shard has below its floor is known by the floor alone.
#[test]
fn a_join_waits_for_the_floor_of_the_lower_shard() {
    let s = left();
    let mut n = above(19);
    refused(&mut n, &join(&s));
    assert_eq!(n.range_start, M);
    assert_eq!(apply(&mut n, &settle(20)), LogResponse::Ok);
    assert_eq!(apply(&mut n, &join(&s)), LogResponse::Appended(2));
    // It is not raised for the join: 19 may have been acknowledged here.
    assert_eq!(n.settled.floor(), Some(test_intent(20).perspective_seq));
}

#[test]
fn only_the_shard_above_joins() {
    let s = left();
    let mut gap = above(25);
    gap.range_start = [0x81; 32];
    refused(&mut gap, &join(&s));
    let mut other = above(25);
    other.shard_id = id(99);
    refused(&mut other, &join(&s));
    let mut split = above(25);
    let begin = LogCommand::BeginSplit {
        number: 4,
        child: id(98),
        midpoint: [0xa0; 32],
    };
    apply(&mut split, &begin);
    refused(&mut split, &join(&s));
}

/// The new shard of a split takes the old one back. What the split said of
/// where its rows come from stays.
#[test]
fn a_split_is_merged_back() {
    let mut s = after_cut();
    let mut n = shard(N);
    let part = s.splits.child(5).unwrap().clone();
    assert_eq!(
        apply(&mut n, &LogCommand::Birth { part }),
        LogResponse::Appended(4)
    );
    apply(&mut s, &LogCommand::EndSplit { number: 5 });
    apply(&mut n, &incorporate(0x91, 40));
    apply(&mut s, &incorporate(0x10, 35));
    assert_eq!(apply(&mut s, &begin_merge(8)), LogResponse::Ok);
    assert_eq!(apply(&mut s, &cut(8)), LogResponse::Appended(5));
    let part = s.splits.child(8).unwrap().clone();
    let join = LogCommand::Join { part };
    assert!(!n.has_joined(id(S)), "it has only the half");
    assert_eq!(apply(&mut n, &join), LogResponse::Appended(6));
    assert!(n.has_joined(id(S)));
    assert_eq!((n.range_start, n.range_end), ([0; 32], END));
    let line = |b: &Born| (b.cut.0, b.at.0, b.whole);
    let line: Vec<_> = n.born.iter().map(line).collect();
    assert_eq!(line, [(3, 3, false), (5, 6, true)]);
    for ms in [20, 30, 35, 40] {
        let again = apply(&mut n, &incorporate(0x10, ms));
        assert_eq!(again, LogResponse::Appended(6), "{ms}");
    }
    // And it can be split again.
    let begin = LogCommand::BeginSplit {
        number: 9,
        child: id(98),
        midpoint: M,
    };
    assert_eq!(apply(&mut n, &begin), LogResponse::Ok);
    assert_eq!(apply(&mut n, &cut(9)), LogResponse::Appended(7));
    assert_eq!((n.range_start, n.range_end), ([0; 32], M));
}

/// `I-L16`: whoever got no answer sends the same again.
#[test]
fn an_append_that_is_sent_twice_is_in_the_log_once() {
    let mut s = begun();
    let chunks = |s: &ShardSmInner| format!("{:?}", s.cluster_chunk_state);
    assert_eq!(apply(&mut s, &once(0x10, 40)), LogResponse::Appended(3));
    let after = (seen(&s), chunks(&s), s.settled.clone());
    // The writes that came in between do not matter.
    assert_eq!(apply(&mut s, &once(0x10, 40)), LogResponse::Appended(3));
    assert_eq!((seen(&s), chunks(&s), s.settled.clone()), after);
    // The floor passes it. Then nobody can tell, and it is not taken.
    assert_eq!(apply(&mut s, &settle(40)), LogResponse::Ok);
    for ms in [35, 40] {
        assert_eq!(apply(&mut s, &once(0x10, ms)), LogResponse::RuledOut(3));
    }
    assert_eq!((seen(&s), chunks(&s)), (after.0, after.1));
    assert_eq!(apply(&mut s, &once(0x10, 41)), LogResponse::Appended(4));
}

/// `I-L16`: the shard that takes another one's range knows what that one took.
#[test]
fn an_append_that_is_sent_across_a_merge_is_in_one_log_once() {
    let mut s = shard(S);
    s.range_end = M;
    apply(&mut s, &LogCommand::SetMinAcks { min_acks: 2 });
    apply(&mut s, &incorporate(0x11, 20));
    assert_eq!(apply(&mut s, &once(0x10, 40)), LogResponse::Appended(2));
    apply(&mut s, &settle(20));
    apply(&mut s, &begin_merge(5));
    assert_eq!(apply(&mut s, &cut(5)), LogResponse::Appended(3));
    assert_eq!(apply(&mut s, &once(0x10, 40)), LogResponse::OutOfRange);
    let mut n = above(25);
    assert_eq!(apply(&mut n, &join(&s)), LogResponse::Appended(2));
    assert_eq!(apply(&mut n, &once(0x10, 40)), LogResponse::Appended(2));
    assert_eq!(apply(&mut n, &once(0x10, 50)), LogResponse::Appended(3));
}

/// `I-L16`: the shard that has the key after a split knows what the one before
/// it took.
#[test]
fn an_append_that_is_sent_across_a_split_is_in_one_log_once() {
    let mut s = begun();
    assert_eq!(apply(&mut s, &once(0x90, 40)), LogResponse::Appended(3));
    assert_eq!(apply(&mut s, &cut(5)), LogResponse::Appended(4));
    // Refused, and so not settled: it goes to the other shard as it is.
    let before = (seen(&s), s.settled.clone());
    for ms in [40, 50] {
        assert_eq!(apply(&mut s, &once(0x90, ms)), LogResponse::OutOfRange);
    }
    assert_eq!((seen(&s), s.settled.clone()), before);
    let part = s.splits.child(5).expect("cut").clone();
    let mut child = shard(part.shard.0.as_u128());
    assert!(matches!(
        apply(&mut child, &LogCommand::Birth { part }),
        LogResponse::Appended(_)
    ));
    let at = child.tip;
    assert_eq!(
        apply(&mut child, &once(0x90, 40)),
        LogResponse::Appended(at)
    );
    assert_eq!(
        apply(&mut child, &once(0x90, 50)),
        LogResponse::Appended(at + 1)
    );
}
