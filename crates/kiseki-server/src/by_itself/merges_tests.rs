#![allow(clippy::unwrap_used)]

use super::merges::{who_is_asked, Against, Asked};
use super::tests::{ns, sid, There, TENANT};
use super::*;
use crate::cluster_control::commands::ShardRecord;
use crate::cluster_control::merges::PreparedMerge;
use kiseki_common::ids::{ChunkId, ChunkRef, SequenceNumber};
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_log::delta::OperationType;
use kiseki_log::raft::MembershipView;
use kiseki_log::raft_store::NewChunkMeta;
use kiseki_log::traits::{AppendChunkAndDeltaRequest, AppendDeltaRequest};

/// Long enough for every pair to be due with [`There::merging`].
const DUE: Duration = Duration::from_millis(50);

/// The first bytes of where they begin.
const THIRDS: [u8; 4] = [0, 0x55, 0xaa, 0xff];

impl There {
    /// Where a pair has to be quiet for a hundredth of a second.
    async fn merging() -> Self {
        // Before there is a store: else no shard ever knows how far it has come.
        std::env::set_var("KISEKI_MIN_ACKS", "1");
        let mut there = There::new().await;
        there.by.pace.window = Duration::from_millis(1);
        there.by.pace.faster = 24 * 360_000;
        there
    }

    /// The namespace `n` with three shards: `100 n + 1` and those after it.
    async fn three(self, n: u128, objects: usize) -> Self {
        self.of_shards(n, THIRDS, objects).await
    }

    async fn of_shards<const N: usize>(self, n: u128, at: [u8; N], objects: usize) -> Self {
        let last = u8::try_from(N - 1).unwrap();
        let shards = (1..=last).map(|k| {
            let bound = |k: u8, rest| {
                let mut bound = [rest; 32];
                bound[0] = at[usize::from(k)];
                bound
            };
            ShardRecord {
                shard_id: sid(100 * n + u128::from(k)),
                range_start: bound(k - 1, 0),
                range_end: bound(k, if k == last { 0xff } else { 0 }),
                leader_node: NodeId(1),
                members: vec![NodeId(1)],
            }
        });
        // As in a server, where every namespace names the bootstrap shard.
        self.with_shards(n, sid(1), shards.collect(), TENANT, objects)
            .await
    }

    /// A namespace that is in no map names `shard` as its own.
    fn is_owned(&self, shard: ShardId) {
        let namespaces = &self.by.room.compositions;
        let of = namespaces.list_namespaces().remove(0);
        namespaces.add_namespace(kiseki_composition::namespace::Namespace {
            id: ns(77),
            shard_id: shard,
            ..of
        });
    }

    /// The decider, after it has seen everything for long enough.
    async fn after_a_while(&mut self) {
        for _ in 0..2 {
            let map = self.map().await;
            self.by.look(&mut self.memory, &map).await;
            self.memory.of_deltas = self.by.look_at_pairs(&self.memory, &map).await;
            tokio::time::sleep(DUE).await;
        }
        self.decides().await;
    }

    async fn merged(&self) -> Vec<Pair> {
        let merges = self.map().await.merges;
        merges.iter().map(|p| (p.lower, p.upper)).collect()
    }

    fn against(&self) -> Vec<(&'static str, i64)> {
        let shown = Against::ALL.map(|by| {
            let gauge = &self.by.gauges.not_merged;
            (by.as_str(), gauge.with_label_values(&[by.as_str()]).get())
        });
        shown.into_iter().filter(|(_, n)| *n > 0).collect()
    }

    /// Nothing is merged, and this is why. Then nothing is on record.
    async fn is_held_back(&mut self, why: &'static str, pairs: i64) {
        self.after_a_while().await;
        assert_eq!(self.merged().await, [], "{why}");
        assert_eq!(self.against(), [(why, pairs)]);
        assert_eq!(self.records(), Vec::<String>::new(), "{why}");
    }

    /// So many entries of a new chunk each.
    async fn writes(&self, shard: ShardId, chunks: usize) {
        for _ in 0..chunks {
            let id = *uuid::Uuid::new_v4().as_bytes();
            let chunk = ChunkId([id, id].concat().try_into().unwrap());
            let done = self.by.store.append_chunk_and_delta(entry(shard, chunk));
            done.await.unwrap();
        }
    }

    async fn merges(&mut self, pair: (u128, u128)) {
        self.after_a_while().await;
        assert_eq!(self.merged().await, [(sid(pair.0), sid(pair.1))]);
    }
}

/// Of one of the shards of [`There::three`].
fn entry(shard: ShardId, chunk: ChunkId) -> AppendChunkAndDeltaRequest {
    let mut key = [1; 32];
    key[0] += THIRDS[(shard.0.as_u128() % 100 - 1) as usize];
    AppendChunkAndDeltaRequest {
        delta: AppendDeltaRequest {
            shard_id: shard,
            tenant_id: TENANT,
            operation: OperationType::Create,
            timestamp: DeltaTimestamp {
                hlc: HybridLogicalClock {
                    physical_ms: 1,
                    logical: 0,
                    node_id: NodeId(1),
                },
                wall: WallTime {
                    millis_since_epoch: 1,
                    timezone: "UTC".into(),
                },
                quality: ClockQuality::Ntp,
            },
            hashed_key: key,
            chunk_refs: vec![ChunkRef::without_secret(chunk)],
            payload: Vec::new(),
            has_inline_data: false,
        },
        new_chunks: vec![NewChunkMeta {
            chunk_id: chunk.0,
            placement: vec![1],
            original_len: 1,
        }],
        inline_payloads: Vec::new(),
    }
}

fn asked(pair: (ShardId, ShardId)) -> Asked {
    Asked {
        pair,
        quiet: Duration::ZERO,
        namespace: ns(1),
        is_refused: false,
        last: None,
    }
}

fn merging(below_pct: u8) -> ControlCommand {
    ControlCommand::SetMergesByItself {
        below_pct: Some(below_pct),
        after_hours: None,
    }
}

fn keep(n: u128, below_pct: Option<u8>) -> ControlCommand {
    ControlCommand::KeepShards {
        tenant_id: TENANT,
        namespace: ns(n),
        below_pct,
    }
}

/// The switch for splits and merges.
fn turn(on: bool) -> ControlCommand {
    ControlCommand::SetSplitsByItself {
        change: crate::cluster_control::by_itself::Change {
            on: Some(on),
            ..Default::default()
        },
    }
}

const ASKED: &str = "requested by the cluster itself, because both are quiet";

/// `I-L13`, `I-A7`: one pair, after both were quiet for long enough, and on record before.
#[tokio::test(flavor = "multi_thread")]
async fn two_quiet_neighbours_are_merged() {
    let mut there = There::merging().await.three(1, 0).await;
    there.decides().await;
    assert_eq!(there.merged().await, [], "nobody has seen them quiet");
    there.merges((101, 102)).await;
    let records = there.records();
    assert_eq!(records.len(), 1);
    let named = format!("merge of shard {} into {}: {ASKED}", sid(101).0, sid(102).0);
    assert!(records[0].ends_with(&named), "{records:?}");
    assert_eq!(there.by.gauges.merges.get(), 1);
    // One at a time, and none of a shard that is merged.
    there.after_a_while().await;
    assert_eq!(there.merged().await.len(), 1);
    assert_eq!(there.records().len(), 1);
}

/// The time begins anew for both, also if the reservation is gone before the next look.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_that_was_asked_for_waits_again() {
    let mut there = There::merging().await.three(1, 0).await;
    there.merges((101, 102)).await;
    let now = Instant::now();
    let since = |a, b| there.by.room.quiet().since((sid(a), sid(b)), now);
    assert_eq!((since(101, 102), since(102, 103)), (None, None));
}

/// A reservation that is gone before the next look at all pairs: other nodes see no more of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_that_another_node_asked_for_waits_again() {
    let mut there = There::merging().await.three(1, 0).await;
    let mut map = there.map().await;
    there.by.look(&mut there.memory, &map).await;
    tokio::time::sleep(DUE).await;
    there.by.look(&mut there.memory, &map).await;
    there.by.look_at_pairs(&there.memory, &map).await;
    let since = |there: &There, a, b| {
        let quiet = there.by.room.quiet();
        quiet.since((sid(a), sid(b)), Instant::now()).is_some()
    };
    there.by.look_for_breaks(&map);
    assert!(since(&there, 101, 102) && since(&there, 102, 103));
    map.merges = vec![PreparedMerge {
        number: 1,
        namespace_id: map.namespaces[0].0.clone(),
        lower: sid(101),
        upper: sid(102),
    }];
    there.by.look_for_breaks(&map);
    assert!(!since(&there, 101, 102) && !since(&there, 102, 103));
}

/// The next pair has its turn meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_that_was_refused_is_left_alone() {
    let mut there = There::merging().await.three(1, 0).await;
    let map = there.map().await;
    there.by.look(&mut there.memory, &map).await;
    tokio::time::sleep(DUE).await;
    there.by.look(&mut there.memory, &map).await;
    there.by.look_at_pairs(&there.memory, &map).await;
    let first = (sid(101), sid(102));
    there.by.room.quiet().is_refused(first, Instant::now());
    there.merges((102, 103)).await;
    assert_eq!(there.against(), [("refused", 1)]);
}

/// The log of the upper one does not take the next merge meanwhile (ADR-034 §2b).
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_merged_while_counts_go_over() {
    let there = There::merging().await.three(1, 0).await;
    let (lower, upper) = (sid(101), sid(102));
    let store = Arc::clone(&there.by.store);
    let [a, b, c] = [0, 0x55, 0xaa].map(|first| {
        let mut key = [0; 32];
        key[0] = first;
        key
    });
    store.tell_range(lower, a, b).await.unwrap();
    store.tell_range(upper, b, c).await.unwrap();
    store.begin_merge(lower, 1, upper).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !store.has_joined(upper, lower).await {
        assert!(Instant::now() < deadline, "never: the join");
        let _ = store.join(upper, lower).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let map = there.map().await;
    let stops = there.by.what_stops_all(&map).await;
    assert_eq!(stops, Some(Against::Another));
    store.seal_counts(lower, 1).await.unwrap();
    store.take_counts(upper).await.unwrap();
    assert_eq!(there.by.what_stops_all(&map).await, None);
}

/// It could not be closed when it is empty.
#[tokio::test(flavor = "multi_thread")]
async fn the_own_shard_of_a_namespace_is_never_the_lower_one() {
    let mut there = There::merging().await.three(1, 0).await;
    there.is_owned(sid(101));
    there.merges((102, 103)).await;
}

/// `I-L11`: one and a half shards for each node.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_leaves_enough_shards() {
    let mut there = There::merging()
        .await
        .of_shards(1, [0, 0x80, 0xff], 0)
        .await;
    there.after_a_while().await;
    assert_eq!((there.merged().await, there.against()), (vec![], vec![]));
    let mut there = there.three(2, 0).await;
    there.merges((201, 202)).await;
}

/// A split comes first, and the switch is for both.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_merged_beside_a_split_or_while_it_is_off() {
    let mut there = There::merging().await.three(1, 0).await.with(9, 10).await;
    there.after_a_while().await;
    assert_eq!(there.split().await, [sid(109)]);
    assert_eq!(there.merged().await, []);
    // It is on its way.
    there.after_a_while().await;
    assert_eq!(there.merged().await, []);
    assert_eq!(there.against(), [("another", 2)]);

    let mut there = There::merging().await.three(1, 0).await;
    there.submit(turn(false)).await;
    there.after_a_while().await;
    assert_eq!((there.merged().await, there.against()), (vec![], vec![]));
    there.submit(turn(true)).await;
    there.merges((101, 102)).await;
}

/// What is set for the cluster, and what the tenant's admin has set: the lower counts.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_keeps_its_shards() {
    let mut there = There::merging().await.three(1, 0).await;
    for (cluster, tenant) in [(0, None), (0, Some(50)), (25, Some(0))] {
        there.submit(merging(cluster)).await;
        there.submit(keep(1, tenant)).await;
        there.after_a_while().await;
        assert_eq!(there.merged().await, [], "{cluster} {tenant:?}");
        assert_eq!(there.against(), [], "they are not even looked at");
    }
    there.submit(keep(1, None)).await;
    there.merges((101, 102)).await;
}

/// 25 per cent of ten objects, for both of the pair.
#[tokio::test(flavor = "multi_thread")]
async fn shards_with_objects_are_not_quiet() {
    // Each of the three has a third of them.
    let mut there = There::merging().await.three(1, 7).await;
    there.after_a_while().await;
    assert_eq!((there.merged().await, there.against()), (vec![], vec![]));
    // The reads of all keys of the lower one would stop for too long.
    there.submit(merging(50)).await;
    there.is_held_back("too_large", 2).await;
    let mut there = There::merging().await.three(1, 4).await;
    there.merges((101, 102)).await;
}

/// The cluster's own records of operations.
#[tokio::test(flavor = "multi_thread")]
async fn the_segments_of_the_audit_log_are_not_merged() {
    let own = NamespaceId::AUDIT_SEGMENTS.0.as_u128();
    let mut there = There::merging().await.three(1, 0).await;
    let mut topology = there.map().await;
    topology.namespaces[0].0 = uuid::Uuid::from_u128(own).to_string();
    there.by.look(&mut there.memory, &topology).await;
    tokio::time::sleep(DUE).await;
    there.by.look(&mut there.memory, &topology).await;
    there.by.look_at_pairs(&there.memory, &topology).await;
    let since = |there: &There| {
        let pair = (sid(101), sid(102));
        there.by.room.quiet().since(pair, Instant::now())
    };
    assert_eq!(since(&there), None);
    let map = there.map().await;
    there.by.look_at_pairs(&there.memory, &map).await;
    assert!(since(&there).is_some());
}

/// Each is said, and nothing is on record.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_against_a_merge_holds_it_back() {
    let mut there = There::merging().await.three(1, 0).await;
    there.by.room.soft_pct = 0;
    there.is_held_back("node", 2).await;
    there.by.room.soft_pct = 100;
    let drain = |draining| ControlCommand::SetNodeDraining {
        node_id: NodeId(1),
        draining,
    };
    there.submit(drain(true)).await;
    there.is_held_back("voter_drains", 2).await;
    there.submit(drain(false)).await;

    // This node, too, is behind what the leader of a shard has.
    let rows = Arc::clone(&there.by.room.compositions);
    let need = |shard, from| {
        let from = SequenceNumber(from);
        rows.with_storage_locked(|rows| rows.need_base(sid(shard), from))
    };
    need(103, 5).unwrap();
    there.after_a_while().await;
    assert_eq!(there.merged().await, [(sid(101), sid(102))]);
    assert_eq!(there.against(), [("node", 1)], "the other pair");
}

/// `I-O6`: a stopped cluster looks quiet. The time begins after it.
#[tokio::test(flavor = "multi_thread")]
async fn maintenance_is_no_time_that_was_quiet() {
    let since = |there: &There, a, b| {
        let pair = (sid(a), sid(b));
        there.by.room.quiet().since(pair, Instant::now())
    };
    let set = |shard_id, on| ControlCommand::SetMaintenance { shard_id, on };
    let mut there = There::merging().await.three(1, 0).await;
    let map = there.map().await;
    for (shard, left) in [(None, [false; 2]), (Some(sid(101)), [false, true])] {
        there.by.look(&mut there.memory, &map).await;
        tokio::time::sleep(DUE).await;
        there.by.look(&mut there.memory, &map).await;
        there.by.look_at_pairs(&there.memory, &map).await;
        assert!(since(&there, 101, 102).is_some());
        assert!(since(&there, 102, 103).is_some());
        there.submit(set(shard, true)).await;
        there
            .until("the log hears of it", |t| {
                let now = t.by.store.maintenance().now();
                now.all || now.has(sid(101))
            })
            .await;
        // Every ten seconds, not only once a minute.
        there.by.look_for_breaks(&map);
        let is = [since(&there, 101, 102), since(&there, 102, 103)].map(|s| s.is_some());
        assert_eq!(is, left, "{shard:?}");
        there.by.look_at_pairs(&there.memory, &map).await;
        let is = [since(&there, 101, 102), since(&there, 102, 103)].map(|s| s.is_some());
        assert_eq!(is, left, "{shard:?}");
        there.submit(set(shard, false)).await;
        there
            .until("the log hears of its end", |t| {
                let now = t.by.store.maintenance().now();
                !now.all && !now.has(sid(101))
            })
            .await;
    }
}

/// To ask the nodes takes time, and to put it on record too.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_that_was_ruled_out_meanwhile_is_not_asked_for() {
    let mut there = There::merging().await.three(1, 0).await;
    there.meanwhile(keep(1, Some(0)));
    there.after_a_while().await;
    assert_eq!(there.merged().await, []);
    let not = "not asked for, as things have changed since";
    assert_eq!(there.ends(), [ASKED, not]);
    // The shards are as quiet as before: it is the switch that counts.
    let mut there = There::merging().await.three(1, 0).await;
    there.meanwhile(turn(false));
    there.after_a_while().await;
    assert_eq!(
        (there.merged().await, there.ends()),
        (vec![], vec![ASKED.into(), not.into()])
    );

    let mut there = There::merging().await.three(1, 0).await;
    there.by.audit = Arc::new(kiseki_audit::testing::RefusingAudit);
    there.after_a_while().await;
    assert_eq!(there.merged().await, [], "nothing that is not on record");
    assert_eq!(there.against(), [("audit", 1)]);
    there.by.audit = Arc::clone(&there.audit) as _;
    there.merges((101, 102)).await;
}

/// `I-L13`: a namespace that was split a short time ago would be split again.
#[tokio::test(flavor = "multi_thread")]
async fn a_namespace_that_was_split_is_left_alone_for_a_while() {
    let mut there = There::merging().await;
    there = there.of_shards(1, [0, 0x40, 0x80, 0xc0, 0xff], 0).await;
    // So that three days are longer than this test.
    there.by.pace.faster = 24 * 3600;
    let mut map = there.map().await;
    there.by.look(&mut there.memory, &map).await;
    tokio::time::sleep(DUE).await;
    there.by.look(&mut there.memory, &map).await;
    let pair = (sid(102), sid(103));
    let mut before = there.map().await;
    before.namespaces[0].2.remove(0);
    there.by.look_at_pairs(&there.memory, &before).await;
    let since = |there: &There| there.by.room.quiet().since(pair, Instant::now());
    assert!(since(&there).is_some());
    let shards = &mut map.namespaces[0].2;
    shards[0].split_from = Some(shards[1].shard_id);
    there.by.look_at_pairs(&there.memory, &map).await;
    assert_eq!(since(&there), None);
}

/// Everybody has to follow and to have room; that both were quiet, those have to say who lead them.
#[tokio::test(flavor = "multi_thread")]
async fn one_node_is_enough_to_hold_a_merge_back() {
    let there = There::merging().await.three(1, 0).await;
    let of = |follows, is_quiet| OfPair { follows, is_quiet };
    let says = |room, as_files: Vec<NamespaceId>, pairs| {
        Answer::Says(Says {
            votes: None,
            room,
            as_files,
            pairs,
        })
    };
    let good = says(true, vec![ns(2)], vec![of(false, false), of(true, true)]);
    let agree = |here: &Answer, other: &Answer| {
        let answers = [(1, here.clone()), (2, other.clone())].into();
        let asked = asked((sid(101), sid(102)));
        there.by.agree_to(1, &asked, &answers)
    };
    assert_eq!(agree(&good, &good), None);
    let not_quiet = says(true, vec![], vec![of(true, true), of(true, false)]);
    assert_eq!(agree(&good, &not_quiet), None, "it leads neither");
    assert_eq!(agree(&not_quiet, &good), Some(Against::Leader));
    let files = says(true, vec![ns(1)], vec![of(true, true); 2]);
    for (other, why) in [
        (files, Against::Files),
        (says(false, vec![], vec![of(true, true); 2]), Against::Node),
        (
            says(true, vec![], vec![of(true, true), of(false, true)]),
            Against::Node,
        ),
        (says(true, vec![], vec![]), Against::Node),
        (Answer::IsOlder, Against::Node),
        (Answer::Silent, Against::Node),
    ] {
        assert_eq!(agree(&good, &other), Some(why), "{other:?}");
    }
    let nobody = asked((sid(901), sid(102)));
    let answers = [(1, good)].into();
    let why = there.by.agree_to(1, &nobody, &answers);
    assert_eq!(why, Some(Against::NoLeader));
}

/// What the control plane says to a request, and what is left of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_for_a_merge_that_comes_to_nothing() {
    let mut there = There::merging().await.three(1, 0).await;
    let refused = ControlResponse::MergeRejected {
        reason: "another".into(),
    };
    let elsewhere = std::io::Error::other("has to forward request to: 2");
    let unknown = std::io::Error::other("gone");
    let reserved = ControlResponse::MergePrepared { number: 9 };
    let (first, second) = ((sid(101), sid(102)), (sid(102), sid(103)));
    for (n, done) in [Ok(refused), Err(elsewhere), Err(unknown), Ok(reserved)]
        .into_iter()
        .enumerate()
    {
        let map = there.map().await;
        there.by.look(&mut there.memory, &map).await;
        tokio::time::sleep(DUE).await;
        there.by.look(&mut there.memory, &map).await;
        there.by.look_at_pairs(&there.memory, &map).await;
        let what = audit_text!["merge of a shard"];
        let held = there.by.asked_for(first, what, done).await;
        assert_eq!(held, (n == 0).then_some(Against::Refused), "{n}");
        let quiet = there.by.room.quiet();
        let now = Instant::now();
        // It was made or may have been, and is given up already.
        assert_eq!(quiet.since(first, now).is_none(), n >= 2, "{n}");
        let due = quiet.due(Duration::ZERO, now);
        let due: Vec<_> = due.iter().map(|due| (due.pair, due.is_refused)).collect();
        let both = [(first, n <= 1), (second, false)];
        assert_eq!(due, &both[..if n >= 2 { 0 } else { 2 }], "{n}");
    }
    let ends = there.ends();
    let ends: Vec<&str> = ends.iter().map(String::as_str).collect();
    assert_eq!(
        ends,
        [
            "refused by the control plane",
            "not asked for, as this node does not lead any more"
        ]
    );
}

/// A node that has not heard of the control plane for a minute takes no writes, so that nothing is
/// written then says nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_time_without_a_control_plane_was_not_quiet() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut there = There::merging().await.three(1, 0).await;
    let recent = Arc::new(AtomicBool::new(true));
    let is_recent = Arc::clone(&recent);
    let mark = there.by.store.maintenance();
    mark.go_by(move || is_recent.load(Ordering::SeqCst));
    let map = there.map().await;
    let since = |there: &There| {
        let pair = (sid(101), sid(102));
        there.by.room.quiet().since(pair, Instant::now())
    };
    there.by.look(&mut there.memory, &map).await;
    tokio::time::sleep(DUE).await;
    there.by.look(&mut there.memory, &map).await;
    there.by.look_at_pairs(&there.memory, &map).await;
    assert!(since(&there).is_some());
    recent.store(false, Ordering::SeqCst);
    there.by.look_for_breaks(&map);
    assert_eq!(since(&there), None);
    there.by.look_at_pairs(&there.memory, &map).await;
    assert_eq!(since(&there), None);
    recent.store(true, Ordering::SeqCst);
    there.by.look_at_pairs(&there.memory, &map).await;
    assert!(since(&there).is_some());
}

/// One at a time in the whole cluster, until the log of the shard before is closed.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_that_is_not_over_stops_all() {
    let there = There::merging().await.three(1, 0).await;
    let mut map = there.map().await;
    assert_eq!(there.by.what_stops_all(&map).await, None);
    map.merged_in = vec!["one".into()];
    assert_eq!(there.by.what_stops_all(&map).await, Some(Against::Open));
    let mut map = there.map().await;
    // One that this node cannot tell anything about.
    map.namespaces[0].2[0].shard_id = sid(999);
    let stops = there.by.what_stops_all(&map).await;
    assert_eq!(stops, Some(Against::Another));
}

/// Of the pair that is asked about: a shard without a leader, or that is not in the map any more.
#[tokio::test(flavor = "multi_thread")]
async fn a_shard_that_nobody_leads_is_not_merged() {
    let there = There::merging().await.three(1, 0).await;
    let mut map = there.map().await;
    let good = asked((sid(101), sid(102)));
    assert_eq!(there.by.held_here(&good, &map).await, None);
    let two = [(sid(999), sid(102)), (sid(101), sid(999))].map(asked);
    for one in &two {
        let held = there.by.held_here(one, &map).await;
        assert_eq!(held, Some(Against::NoLeader));
    }
    let questions = there.by.questions(&[two[0], good, two[1]], &map).await;
    let is: Vec<bool> = questions.iter().map(Option::is_some).collect();
    assert_eq!(is, [false, true, false]);
    map.namespaces[0].2.remove(0);
    let held = there.by.held_here(&good, &map).await;
    assert_eq!(held, Some(Against::Another));
}

/// Its rows of chunks change hands too. One that small objects are kept out of has few objects for
/// each, and one with large objects many.
#[tokio::test(flavor = "multi_thread")]
async fn a_shard_with_many_chunks_is_not_the_lower_one() {
    let there = There::merging().await.three(1, 0).await;
    there.writes(sid(101), 1).await;
    let (map, pair) = (there.map().await, asked((sid(101), sid(102))));
    assert_eq!(there.by.held_here(&pair, &map).await, None);
    there.writes(sid(101), 1).await;
    let held = there.by.held_here(&pair, &map).await;
    assert_eq!(held, Some(Against::TooLarge));
    // The other one keeps its own.
    there.writes(sid(102), 2).await;
    let pair = asked((sid(102), sid(103)));
    let held = there.by.held_here(&pair, &map).await;
    assert_eq!(held, Some(Against::TooLarge));
}

/// `I-L13`: a log that small objects are kept out of looks quiet.
#[tokio::test(flavor = "multi_thread")]
async fn a_log_is_not_quiet_because_less_goes_into_it() {
    let mut there = There::merging().await.three(1, 0).await;
    // So that a few entries are no load, and as many objects of the largest size are one.
    there.by.pace.smaller = 1;
    let map = there.map().await;
    there.by.look(&mut there.memory, &map).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    there.writes(sid(102), 60).await;
    there.by.look(&mut there.memory, &map).await;
    let shards = Shards::of(&map);
    let records = &map.namespaces[0].2;
    let ones = there.by.ones(ns(1), records, &there.memory, &shards).await;
    let of = |n: usize| {
        let (one, as_split) = ones.as_ref().unwrap()[n];
        (one.writes.unwrap(), as_split.unwrap())
    };
    assert_eq!(of(0), (0, 0));
    let (at_most, as_split) = of(1);
    assert!(at_most > as_split * 10, "{at_most} {as_split}");
    // However slow this machine is now, the one is over a quarter of the limit and the other is not.
    there.by.pace.smaller = map.by_itself.limits().writes / at_most;
    let of_deltas = there.by.look_at_pairs(&there.memory, &map).await;
    assert_eq!(of_deltas, 2, "{at_most} {as_split}");
    let quiet = there.by.room.quiet();
    assert_eq!(quiet.since((sid(101), sid(102)), Instant::now()), None);
}

/// Seven times as long as a pair has to be quiet, and three days at least.
#[tokio::test(flavor = "multi_thread")]
async fn how_long_a_namespace_rests_after_a_split() {
    let mut there = There::merging().await;
    there.by.pace.faster = 1;
    let hour = Duration::from_secs(3600);
    for (hours, rest) in [(1, 72), (10, 72), (11, 77), (24, 168), (720, 5040)] {
        let set = ControlCommand::SetMergesByItself {
            below_pct: None,
            after_hours: Some(hours),
        };
        there.submit(set).await;
        let map = there.map().await;
        assert_eq!(there.by.rest(&map), hour * rest, "{hours}");
    }
}

/// As the closing of the shard does afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_has_one_of_the_two_is_asked() {
    let there = There::merging().await.three(1, 0).await;
    let mut map = there.map().await;
    let view = |voters: &[u64], learners: &[u64]| {
        let mut view = there.by.store.membership_view(sid(101)).unwrap();
        view.voters = voters.iter().copied().collect();
        view.learners = learners.iter().copied().collect();
        view
    };
    let views: Vec<MembershipView> = vec![view(&[1, 2], &[5]), view(&[3], &[])];
    let is = |map: &Topology| {
        let nodes = who_is_asked([1, 4].into_iter(), views.iter().cloned(), map);
        nodes.into_iter().collect::<Vec<_>>()
    };
    assert_eq!(is(&map), [1, 2, 3, 4, 5]);
    map.evicted.extend([NodeId(2), NodeId(4)]);
    assert_eq!(is(&map), [1, 3, 5]);
}

/// Once a day, when nothing has come of it for a week and a day.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_that_waits_for_long_is_told() {
    let mut there = There::merging().await.three(1, 0).await;
    let map = there.map().await;
    let pair = (sid(101), sid(102));
    there.by.look(&mut there.memory, &map).await;
    tokio::time::sleep(DUE).await;
    there.by.look(&mut there.memory, &map).await;
    there.by.look_at_pairs(&there.memory, &map).await;
    // A day is a hundredth of a second.
    let day = Duration::from_millis(10);
    let of = |days: u32| Asked {
        quiet: day * days,
        ..asked(pair)
    };
    let held = [(pair, Against::Node)].into();
    let none = HashMap::new();
    let tells = |days| there.by.tell(&[of(days)], &held, &none, &map);
    assert_eq!(tells(7), []);
    assert_eq!(tells(8), [pair]);
    assert_eq!(tells(8), []);
    tokio::time::sleep(day * 2).await;
    assert_eq!(tells(8), [pair]);
    tokio::time::sleep(day * 2).await;
    assert_eq!(there.by.tell(&[of(8)], &none_held(), &none, &map), []);
}

fn none_held() -> HashMap<Pair, Against> {
    HashMap::new()
}

/// Each pair costs the leaders of two shards a round, and all of them can be held back for ever.
#[tokio::test(flavor = "multi_thread")]
async fn the_nodes_are_asked_about_a_few_pairs_at_once() {
    let mut there = There::merging().await;
    there = there.of_shards(1, [0, 0x40, 0x80, 0xc0, 0xff], 0).await;
    // Three pairs.
    there.by.pace.pairs = 2;
    // Whatever is due has been for long.
    there.by.pace.faster *= 10;
    there.by.room.soft_pct = 0;
    let due = |there: &There| -> Vec<Pair> {
        let due = there.by.room.quiet().due(Duration::ZERO, Instant::now());
        due.into_iter().map(|due| due.pair).collect()
    };
    there.after_a_while().await;
    assert_eq!(there.against(), [("node", 2), ("turn", 1)]);
    let last = (sid(103), sid(104));
    assert_eq!(due(&there)[0], last, "each has its turn");
    // Whether a pair is told is said of those that were asked about.
    let is_to_tell = |there: &There, pair| {
        let mut quiet = there.by.room.quiet();
        quiet.is_to_tell(pair, DUE * 1000, Instant::now())
    };
    assert!(!is_to_tell(&there, (sid(101), sid(102))));
    assert!(is_to_tell(&there, last));
    there.after_a_while().await;
    // It was asked about, and then one of the others.
    assert_eq!(due(&there)[1], last);
    // What was said of the others before still counts.
    assert_eq!(there.against(), [("node", 3)]);
}

/// What this node knows by itself it asks nobody: such a pair would be due for ever.
#[tokio::test(flavor = "multi_thread")]
async fn a_bucket_with_directories_is_left_alone_without_a_question() {
    let there = There::merging().await.three(1, 0).await;
    let (map, pair) = (there.map().await, asked((sid(101), sid(102))));
    assert_eq!(there.by.held_here(&pair, &map).await, None);
    let batch = kiseki_composition::persistent::HydrationBatch {
        shard_id: sid(101),
        puts: vec![],
        removes: vec![],
        owned: vec![],
        name_ops: vec![],
        namespaces: vec![],
        new_last_applied_seq: SequenceNumber(1),
        stuck_state: None,
        halted: None,
        migrated_chunk_evictions: vec![],
        gone: kiseki_composition::rights::JudgedBy::default(),
        as_files: vec![ns(1)],
    };
    let rows = &there.by.room.compositions;
    let applied = rows.with_storage_locked(|rows| rows.apply_hydration_batch(batch));
    applied.unwrap();
    let held = there.by.held_here(&pair, &map).await;
    assert_eq!(held, Some(Against::Files));
}
