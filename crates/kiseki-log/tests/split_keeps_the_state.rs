//! ADR-033 §3a on a real 3-voter durable shard: a split while writes go on
//! (`I-L17`). Every acknowledged write is in one of the two logs, once.
//!
//! Plain `#[test]` with an owned runtime, as in `intent_put_and_fan.rs`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::doc_markdown)]

#[path = "common/ports.rs"]
mod ports;
#[path = "common/sealed.rs"]
mod sealed;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kiseki_common::ids::{ChunkId, ChunkRef, NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_common::inline_store::InlineStore;
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_log::delta::OperationType;
use kiseki_log::error::LogError;
use kiseki_log::intent::{PerspectiveSeq, WriteIntent};
use kiseki_log::raft_store::NewChunkMeta;
use kiseki_log::shard::{ShardConfig, ShardState};
use kiseki_log::splitting::Splits;
use kiseki_log::traits::{
    AppendChunkAndDeltaRequest, AppendDeltaRequest, LogOps, ReadDeltasRequest,
};
use kiseki_log::RaftShardStore;

const S: ShardId = ShardId(uuid::Uuid::from_u128(0x0117_0001));
const N: ShardId = ShardId(uuid::Uuid::from_u128(0x0117_0002));
const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(0x0117_0003));
const NODES: [u64; 3] = [1, 2, 3];
const MIDPOINT: [u8; 32] = [0x80; 32];

fn now_ms() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    u64::try_from(now.as_millis()).unwrap()
}

/// Write number `n`, with a key in the lower half or the upper one.
fn intent(shard_id: ShardId, n: u32, upper: bool) -> WriteIntent {
    let physical_ms = now_ms();
    let hlc = HybridLogicalClock {
        physical_ms,
        logical: n,
        node_id: NodeId(1),
    };
    let mut hashed_key = [if upper { 0x90 } else { 0x10 }; 32];
    hashed_key[28..].copy_from_slice(&n.to_be_bytes());
    WriteIntent {
        perspective_seq: PerspectiveSeq(hlc),
        idempotency_key: None,
        append: AppendChunkAndDeltaRequest {
            delta: AppendDeltaRequest {
                shard_id,
                tenant_id: TENANT,
                operation: OperationType::Create,
                timestamp: DeltaTimestamp {
                    hlc,
                    wall: WallTime {
                        millis_since_epoch: physical_ms,
                        timezone: "UTC".into(),
                    },
                    quality: ClockQuality::Ntp,
                },
                hashed_key,
                chunk_refs: vec![],
                payload: sealed::sealed(&[1]),
                has_inline_data: false,
            },
            new_chunks: vec![],
            inline_payloads: vec![],
        },
    }
}

#[derive(Default)]
struct Bytes(
    std::sync::Mutex<std::collections::HashMap<kiseki_common::inline_store::InlineKey, Vec<u8>>>,
);

impl InlineStore for Bytes {
    fn put(
        &self,
        key: &kiseki_common::inline_store::InlineKey,
        data: &[u8],
    ) -> std::io::Result<bool> {
        Ok(self.0.lock().unwrap().insert(*key, data.to_vec()).is_none())
    }
    fn get(
        &self,
        key: &kiseki_common::inline_store::InlineKey,
    ) -> std::io::Result<Option<Vec<u8>>> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }
    fn delete(&self, key: &kiseki_common::inline_store::InlineKey) -> std::io::Result<bool> {
        Ok(self.0.lock().unwrap().remove(key).is_some())
    }
}

struct Cluster {
    peers: BTreeMap<u64, String>,
    dirs: BTreeMap<u64, tempfile::TempDir>,
    up: BTreeMap<u64, RaftShardStore>,
    rt: tokio::runtime::Runtime,
}

impl Cluster {
    fn new() -> Self {
        Self::begun_by(1)
    }

    /// The node that begins a group leads it at first: the others know of no
    /// member that they could ask for a vote.
    fn begun_by(first: u64) -> Self {
        let ports = ports::find_ports(NODES.len());
        let addrs = ports.iter().map(|p| format!("127.0.0.1:{p}"));
        let mut cluster = Self {
            peers: NODES.into_iter().zip(addrs).collect(),
            dirs: NODES.map(|n| (n, tempfile::tempdir().unwrap())).into(),
            up: BTreeMap::new(),
            rt: tokio::runtime::Runtime::new().unwrap(),
        };
        for node in NODES {
            cluster.start(node);
        }
        cluster.up[&first].initialize_shard(S).unwrap();
        cluster
    }

    fn start(&mut self, node: u64) {
        let dir = Some(self.dirs[&node].path().to_path_buf());
        let store = RaftShardStore::new(node, self.peers.clone(), dir)
            .with_inline_store(std::sync::Arc::new(Bytes::default()));
        let addr = Some(self.peers[&node].as_str());
        store.create_shard(S, TENANT, NodeId(node), ShardConfig::default(), addr);
        self.up.insert(node, store);
    }

    fn open_child(&self) {
        self.open_child_begun_by(1);
    }

    fn open_child_begun_by(&self, first: u64) {
        for (node, store) in &self.up {
            store
                .create_child_shard(N, TENANT, S, Some(&self.peers[node]))
                .unwrap();
        }
        self.up[&first].initialize_shard(N).unwrap();
    }

    fn leader(&self, shard: ShardId) -> u64 {
        let mut leader = None;
        eventually("a leader", || {
            leader = self.up[&1].membership_view(shard).unwrap().leader;
            leader.is_some()
        });
        leader.unwrap()
    }

    /// A node that neither leads S nor is the one the tests write through.
    fn bystander(&self) -> u64 {
        let leader = self.leader(S);
        let other = |n: &u64| *n != leader && *n != 1;
        NODES.into_iter().rfind(other).unwrap()
    }

    fn voter_record(&self, node: u64) -> std::path::PathBuf {
        let shard = self.dirs[&node].path().join(S.0.to_string());
        shard.join("intents.voter")
    }

    fn write(&self, shard: ShardId, write: WriteIntent) -> Result<(), LogError> {
        let put = self.up[&1].put_intent_and_fan(shard, write);
        self.rt.block_on(put)
    }

    fn begin(&self, number: u64) -> Result<(), LogError> {
        let leader = &self.up[&self.leader(S)];
        self.rt.block_on(leader.begin_split(S, number, N, MIDPOINT))
    }

    fn splits(&self, node: u64) -> Splits {
        self.rt.block_on(self.up[&node].splits(S)).unwrap()
    }

    fn state(&self, node: u64) -> ShardState {
        let health = self.up[&node].shard_health(S);
        self.rt.block_on(health).unwrap().state
    }

    /// The sequences and keys in the log of `shard` on `node`.
    fn log(&self, node: u64, shard: ShardId) -> Vec<(u64, OperationType, [u8; 32])> {
        let all = ReadDeltasRequest {
            shard_id: shard,
            from: SequenceNumber(1),
            to: SequenceNumber(u64::MAX),
        };
        let deltas = self.rt.block_on(self.up[&node].read_deltas(all)).unwrap();
        let entry = |d: &kiseki_log::delta::Delta| {
            (d.header.sequence.0, d.header.operation, d.header.hashed_key)
        };
        deltas.iter().map(entry).collect()
    }
}

fn eventually(what: &str, mut holds: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !holds() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "slow: 3-node Raft with writes and a restart"]
#[allow(clippy::too_many_lines)] // one story, told in order
fn a_split_under_load_loses_and_doubles_no_acknowledged_write() {
    let mut cluster = Cluster::new();
    eventually("a first write", || {
        cluster.write(S, intent(S, 0, false)).is_ok()
    });
    cluster.open_child();
    cluster.leader(N);

    let stop = AtomicBool::new(false);
    let acknowledged = std::thread::scope(|scope| {
        let (cluster, stop) = (&cluster, &stop);
        let writers = [false, true].map(|upper| {
            scope.spawn(move || {
                let (mut acknowledged, mut failed) = (Vec::new(), 0);
                for n in 1.. {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let write = intent(S, n * 2 + u32::from(upper), upper);
                    match cluster.write(S, write.clone()) {
                        Ok(()) => acknowledged.push(write),
                        Err(LogError::KeyOutOfRange(_)) => {}
                        Err(_) => failed += 1,
                    }
                }
                // What was on its way when the voters stopped. The others wait.
                assert!(failed <= 2, "{failed} writes failed, upper half: {upper}");
                acknowledged
            })
        });
        std::thread::sleep(Duration::from_secs(1));
        cluster.begin(5).unwrap();
        eventually("the cut on every node", || {
            NODES.iter().all(|n| cluster.splits(*n).child(5).is_some())
        });
        std::thread::sleep(Duration::from_millis(500));
        stop.store(true, Ordering::Release);
        writers.map(|w| w.join().unwrap())
    });
    let [lower, upper] = &acknowledged;
    assert!(upper.len() > 10 && lower.len() > upper.len());

    // The lower half never stopped, and the upper one takes nothing more.
    let refused = cluster.write(S, intent(S, 1_000_001, true));
    assert!(
        matches!(refused, Err(LogError::KeyOutOfRange(_))),
        "{refused:?}"
    );
    let part = cluster.splits(1).child(5).unwrap().clone();
    let health = cluster.up[&1].shard_health(S);
    assert_eq!(cluster.rt.block_on(health).unwrap().children, [N]);
    let cut = part.cut.0;
    let key = |w: &WriteIntent| w.append.delta.hashed_key;
    eventually("all acknowledged writes in the log, once", || {
        let log = cluster.log(1, S);
        let times = |k| log.iter().filter(|(_, _, key)| *key == k).count();
        lower.iter().chain(upper).all(|w| times(key(w)) == 1)
    });
    for (seq, kind, key) in cluster.log(1, S) {
        assert!(seq <= cut || key < MIDPOINT, "an upper key behind the cut");
        assert_eq!(kind == OperationType::ShardCut, seq == cut);
    }

    // The new shard goes on behind the cut. It does not take a copy of what
    // the other one has.
    eventually("a write to the new shard", || {
        cluster.write(N, intent(N, 7, true)).is_ok()
    });
    let mut copy = upper.last().unwrap().clone();
    copy.append.delta.shard_id = N;
    let answer = cluster.write(N, copy.clone());
    assert!(answer.is_ok(), "{answer:?}");
    assert!(cluster.write(N, intent(N, 8, false)).is_err());
    eventually("the new shard's log", || cluster.log(2, N).len() >= 2);
    std::thread::sleep(Duration::from_secs(1));
    let born = cluster.log(2, N);
    assert_eq!((born[0].0, born[0].1), (cut + 1, OperationType::ShardBirth));
    assert!(born.iter().all(|(_, _, k)| *k != key(&copy)));

    // ADR-059 D7: the shard that lost a key says so, whichever node is asked,
    // and also if it has the others. The one that has it knows of the write.
    let asked = |node: u64, shard, keys: &[[u8; 32]]| {
        let barrier = cluster.up[&node].rights_barrier(shard, keys);
        cluster.rt.block_on(barrier)
    };
    let (below, above) = (key(lower.last().unwrap()), key(upper.last().unwrap()));
    for node in NODES {
        eventually("a rights barrier", || asked(node, S, &[below]).is_ok());
        for keys in [&[above][..], &[below, above]] {
            let refused = asked(node, S, keys);
            assert!(
                matches!(refused, Err(LogError::KeyOutOfRange(_))),
                "{refused:?}"
            );
        }
        let write = intent(N, 100 + u32::try_from(node).unwrap(), true);
        cluster.write(N, write.clone()).unwrap();
        let mut tip = None;
        eventually("a rights barrier of the new shard", || {
            tip = asked(node, N, &[key(&write)]).ok();
            tip.is_some()
        });
        let log = cluster.log(cluster.leader(N), N);
        let at = log.iter().find(|(_, _, k)| *k == key(&write));
        assert!(at.is_some_and(|(seq, ..)| *seq <= tip.unwrap().0), "missed");
    }

    // I-SF5. The new shard's log does not have what was before the cut. A node
    // whose rows have not come yet does not know what it lacks, whatever its
    // log says. Another one, that is away, may have it.
    drop(cluster.up.remove(&3));
    let node = &cluster.up[&1];
    let holders = || cluster.rt.block_on(node.base_holders(N, &NODES)).unwrap();
    let nowhere = || {
        let ask = node.fetch_missing_payloads(N, vec![[7; 32]], cut);
        cluster.rt.block_on(ask).unwrap().nowhere
    };
    let at = |of: u64, seq| {
        let seq = SequenceNumber(seq);
        cluster.up[&of].report_consumer_position(N, "hydrator", seq);
    };
    at(2, cut - 1);
    assert_eq!((holders(), nowhere()), ([].into(), false));
    at(2, cut);
    assert_eq!((holders(), nowhere()), ([2].into(), true));

    // A node that restarts knows both.
    cluster.start(3);
    cluster.up[&3]
        .create_child_shard(N, TENANT, S, Some(&cluster.peers[&3]))
        .unwrap();
    eventually("the restarted node", || {
        cluster.splits(3).child(5) == Some(&part) && cluster.log(3, N) == cluster.log(1, N)
    });
}

/// B may have lost its last intents and C is away: nobody can say what was
/// acknowledged for the upper half. The split is given up, and the shard takes
/// its writes again.
#[test]
#[ignore = "slow: 3-node Raft with a restart"]
fn a_split_whose_voters_cannot_be_counted_is_given_up() {
    let mut cluster = Cluster::new();
    eventually("a first write", || {
        cluster.write(S, intent(S, 0, true)).is_ok()
    });
    let away = cluster.bystander();
    let lost = NODES.into_iter().find(|n| *n != away && *n != 1).unwrap();
    drop(cluster.up.remove(&lost));
    let record = cluster.voter_record(lost);
    let mut bytes = std::fs::read(&record).unwrap();
    bytes[0] ^= 1; // another boot
    bytes[16] = 0; // no clean stop
    std::fs::write(&record, bytes).unwrap();
    drop(cluster.up.remove(&away));
    cluster.start(lost);

    let number = std::cell::Cell::new(4);
    eventually("a begin", || {
        number.set(number.get() + 1);
        cluster.begin(number.get()).is_ok()
    });
    assert_eq!(cluster.state(1), ShardState::Splitting);
    let _ = cluster.write(S, intent(S, 8, true));
    assert_eq!(cluster.splits(1).begun(), None, "the write did not wait");
    eventually("the split given up", || {
        cluster.state(1) == ShardState::Healthy
    });
    assert_eq!(cluster.splits(1).children(), []);
    eventually("a write to the upper half", || {
        cluster.write(S, intent(S, 9, true)).is_ok()
    });
}

/// One voter takes connections and answers nothing, as a machine without power
/// may seem to do. The others are enough to cut.
#[test]
#[ignore = "slow: 3-node Raft"]
fn a_voter_that_hangs_does_not_end_the_split() {
    let mut cluster = Cluster::new();
    eventually("a first write", || {
        cluster.write(S, intent(S, 0, true)).is_ok()
    });
    let hangs = cluster.bystander();
    drop(cluster.up.remove(&hangs));
    let _silent = std::net::TcpListener::bind(&cluster.peers[&hangs]).unwrap();
    // The leader has a round open that waits for that voter.
    std::thread::sleep(Duration::from_secs(6));
    cluster.begin(5).unwrap();
    eventually("the cut or the abort", || {
        cluster.splits(cluster.leader(S)).begun().is_none()
            || cluster.splits(cluster.leader(S)).child(5).is_some()
    });
    assert!(cluster.splits(cluster.leader(S)).child(5).is_some());
}

/// The leader's own disk takes no voter record any more. The others are enough
/// to cut, and the shard goes on.
#[test]
#[ignore = "slow: 3-node Raft"]
fn a_leader_that_cannot_note_the_split_does_not_stop_the_shard() {
    let cluster = Cluster::new();
    eventually("a first write", || {
        cluster.write(S, intent(S, 0, true)).is_ok()
    });
    let leader = cluster.leader(S);
    let record = cluster.voter_record(leader);
    std::fs::create_dir(record.with_extension("voter.new")).unwrap();
    cluster.begin(5).unwrap();
    eventually("the cut", || cluster.splits(leader).child(5).is_some());
    let write = intent(S, 1, false);
    eventually("a write to the lower half", || {
        cluster.write(S, write.clone()).is_ok()
    });
    let key = write.append.delta.hashed_key;
    eventually("it in the log", || {
        cluster.log(leader, S).iter().any(|(_, _, k)| *k == key)
    });
}

/// I-L14: the new shard takes the old one back while both take writes. Every
/// acknowledged write is in one log, once, and the upper shard never stops.
#[test]
#[ignore = "slow: 3-node Raft with writes and a restart"]
fn a_merge_under_load_loses_and_doubles_no_acknowledged_write() {
    let mut cluster = Cluster::new();
    eventually("a first write", || {
        cluster.write(S, intent(S, 0, false)).is_ok()
    });
    cluster.open_child();
    let n_leader = cluster.leader(N);
    // I-V3: nothing is acknowledged in a shard without a birth, so a read of
    // the whole namespace does not wait for it.
    let asked = Instant::now();
    let barrier = cluster.up[&n_leader].read_barrier(N);
    assert_eq!(cluster.rt.block_on(barrier).unwrap(), SequenceNumber(0));
    assert!(asked.elapsed() < Duration::from_secs(1));

    cluster.begin(5).unwrap();
    eventually("a write to the new shard", || {
        cluster.write(N, intent(N, 1, true)).is_ok()
    });
    let end = |number| {
        let leader = &cluster.up[&cluster.leader(S)];
        cluster.rt.block_on(leader.end_split(S, number))
    };
    eventually("the end of the split", || end(5).is_ok());

    let stop = AtomicBool::new(false);
    let acknowledged = std::thread::scope(|scope| {
        let (cluster, stop) = (&cluster, &stop);
        let writers = [false, true].map(|upper| {
            scope.spawn(move || {
                let mut shard = if upper { N } else { S };
                let (mut acknowledged, mut failed) = (Vec::new(), 0);
                for n in 1.. {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let write = intent(shard, n * 2 + u32::from(upper), upper);
                    match cluster.write(shard, write.clone()) {
                        Ok(()) => acknowledged.push((shard, write)),
                        Err(LogError::KeyOutOfRange(_)) => {
                            assert!(!upper, "the upper shard keeps its range");
                            shard = N;
                        }
                        Err(_) => failed += 1,
                    }
                }
                assert!(!upper || failed == 0, "{failed} writes to the upper shard");
                acknowledged
            })
        });
        std::thread::sleep(Duration::from_secs(1));
        let leader = &cluster.up[&cluster.leader(S)];
        cluster.rt.block_on(leader.begin_merge(S, 8, N)).unwrap();
        eventually("the join", || {
            let leader = &cluster.up[&cluster.leader(N)];
            cluster.rt.block_on(leader.join(N, S)).is_ok()
        });
        std::thread::sleep(Duration::from_millis(500));
        stop.store(true, Ordering::Release);
        writers.map(|w| w.join().unwrap())
    });
    let [lower, upper] = &acknowledged;
    let after = lower.iter().filter(|(shard, _)| *shard == N).count();
    assert!(upper.len() > 10 && after > 5 && lower.len() > after + 5);

    let part = cluster.splits(1).child(8).unwrap().clone();
    eventually("all acknowledged writes in a log, once", || {
        let logs = [cluster.log(1, S), cluster.log(1, N)];
        let times = |k| logs.iter().flatten().filter(|e| e.2 == k).count();
        let key = |w: &WriteIntent| w.append.delta.hashed_key;
        lower.iter().chain(upper).all(|(_, w)| times(key(w)) == 1)
    });
    assert!(cluster.log(1, S).iter().all(|e| e.0 <= part.cut.0));
    // An intent that the lower shard's log has does not enter the other one.
    let (_, mut copy) = lower.iter().rfind(|(of, _)| *of == S).unwrap().clone();
    copy.append.delta.shard_id = N;
    let answer = cluster.write(N, copy.clone());
    assert!(answer.is_ok(), "{answer:?}");
    std::thread::sleep(Duration::from_secs(1));
    let key = copy.append.delta.hashed_key;
    assert!(cluster.log(1, N).iter().all(|e| e.2 != key));

    // A node that restarts knows both.
    drop(cluster.up.remove(&3));
    cluster.start(3);
    cluster.up[&3]
        .create_child_shard(N, TENANT, S, Some(&cluster.peers[&3]))
        .unwrap();
    eventually("the restarted node", || {
        cluster.splits(3).child(8) == Some(&part) && cluster.log(3, N) == cluster.log(1, N)
    });
}

/// I-L14, I-L16: the node that leads both shards stops once the merge has
/// begun, or once it is cut. The others bring it to its end, and every
/// acknowledged write is in one log.
#[test]
#[ignore = "slow: 3-node Raft with elections"]
fn a_merge_goes_on_under_new_leaders() {
    for wait_for_the_cut in [false, true] {
        let mut cluster = Cluster::begun_by(3);
        eventually("a first write", || {
            cluster.write(S, intent(S, 0, false)).is_ok()
        });
        cluster.open_child_begun_by(3);
        cluster.leader(N);
        cluster.begin(5).unwrap();
        eventually("a write to the new shard", || {
            cluster.write(N, intent(N, 1, true)).is_ok()
        });
        eventually("the end of the split", || {
            let leader = &cluster.up[&cluster.leader(S)];
            cluster.rt.block_on(leader.end_split(S, 5)).is_ok()
        });
        for shard in [S, N] {
            // Only a node that stood still for seconds has lost the lead.
            eventually("node 3 leads", || {
                let leader = cluster.leader(shard);
                if leader != 3 {
                    let give = cluster.up[&leader].transfer_leader(shard, 3);
                    let _ = cluster.rt.block_on(give);
                }
                leader == 3
            });
        }
        let writes: Vec<_> = (2..20).map(|n| intent(S, n, false)).collect();
        for write in &writes {
            cluster.write(S, write.clone()).unwrap();
        }
        let begin = cluster.up[&3].begin_merge(S, 8, N);
        cluster.rt.block_on(begin).unwrap();
        if wait_for_the_cut {
            eventually("the cut on every node", || {
                NODES.iter().all(|n| cluster.splits(*n).child(8).is_some())
            });
        }
        drop(cluster.up.remove(&3));

        // The new leader may have ruled out what was not cut in time.
        let mut number = 8;
        eventually("the join", || {
            for node in [1, 2] {
                let log = cluster.splits(node);
                if log.ruled_out(number) && log.begun().is_none() {
                    let again = cluster.up[&node].begin_merge(S, number + 1, N);
                    number += u64::from(cluster.rt.block_on(again).is_ok());
                }
                if cluster.rt.block_on(cluster.up[&node].join(N, S)).is_ok() {
                    return true;
                }
            }
            false
        });
        assert!(number == 8 || !wait_for_the_cut);
        eventually("a write to the range that came", || {
            cluster.write(N, intent(N, 50, false)).is_ok()
        });
        cluster.start(3);
        cluster.up[&3]
            .create_child_shard(N, TENANT, S, Some(&cluster.peers[&3]))
            .unwrap();
        eventually("the same logs on every node", || {
            [S, N].iter().all(|shard| {
                let logs = NODES.map(|n| cluster.log(n, *shard));
                logs[0] == logs[1] && logs[1] == logs[2]
            })
        });
        let logs = [cluster.log(1, S), cluster.log(1, N)];
        for write in &writes {
            let key = write.append.delta.hashed_key;
            let times = logs.iter().flatten().filter(|e| e.2 == key).count();
            assert_eq!(times, 1, "{key:?}");
        }
    }
}

/// ADR-034 §2b, I-C2: the counts of the lower shard go to the upper one, each once, and more of
/// them than one entry takes. Meanwhile no reference is given up, and nothing else begins there.
#[test]
#[ignore = "slow: 3-node Raft with a restart"]
#[allow(clippy::too_many_lines)] // one story, told in order
fn a_merge_hands_every_count_over_once() {
    const CHUNKS: u32 = 2_500;
    let chunk = |n: u32| {
        let mut id = [7; 32];
        id[..4].copy_from_slice(&n.to_be_bytes());
        ChunkId(id)
    };
    let object = |shard, n, upper, chunks: std::ops::Range<u32>| {
        let mut write = intent(shard, n, upper);
        let refs = chunks.clone().map(|c| ChunkRef::without_secret(chunk(c)));
        write.append.delta.chunk_refs = refs.collect();
        let new = chunks.map(|c| NewChunkMeta {
            chunk_id: chunk(c).0,
            placement: NODES.to_vec(),
            original_len: 9,
        });
        write.append.new_chunks = new.collect();
        write
    };
    let mut cluster = Cluster::new();
    eventually("an object with all chunks", || {
        cluster.write(S, object(S, 0, false, 0..CHUNKS)).is_ok()
    });
    cluster.open_child();
    cluster.leader(N);
    cluster.begin(5).unwrap();
    // The last hundred are used in the upper shard as well.
    let used_twice = CHUNKS - 100;
    eventually("an object of the new shard", || {
        let write = object(N, 1, true, used_twice..CHUNKS);
        cluster.write(N, write).is_ok()
    });
    let s =
        |f: &dyn Fn(&RaftShardStore) -> Result<(), LogError>| f(&cluster.up[&cluster.leader(S)]);
    let run = &cluster.rt;
    eventually("the end of the split", || {
        s(&|l| run.block_on(l.end_split(S, 5))).is_ok()
    });
    s(&|l| run.block_on(l.begin_merge(S, 8, N))).unwrap();
    eventually("the join", || {
        let leader = &cluster.up[&cluster.leader(N)];
        run.block_on(leader.join(N, S)).is_ok()
    });

    // The one that takes them is not the one that joined.
    let first = cluster.leader(N);
    let next = first % 3 + 1;
    eventually("another leader", || {
        let _ = run.block_on(cluster.up[&first].transfer_leader(N, next));
        std::thread::sleep(Duration::from_millis(500));
        cluster.leader(N) != first
    });
    let taker = &cluster.up[&cluster.leader(N)];
    let early = run.block_on(taker.take_counts(N));
    assert!(matches!(early, Err(LogError::Unavailable)), "{early:?}");
    let split = run.block_on(taker.begin_split(N, 9, ShardId(uuid::Uuid::from_u128(9)), MIDPOINT));
    assert!(
        matches!(split, Err(LogError::ShardBusy { .. })),
        "{split:?}"
    );
    let stranger = run.block_on(taker.promote_learner(N, 4));
    assert!(
        matches!(stranger, Err(LogError::ShardBusy { .. })),
        "{stranger:?}"
    );

    s(&|l| run.block_on(l.seal_counts(S, 8))).unwrap();
    let give_up = |shard, n| {
        let leader = &cluster.up[&cluster.leader(shard)];
        run.block_on(leader.decrement_chunk_refcount(shard, TENANT, chunk(n)))
    };
    let refused = give_up(S, 1);
    assert!(
        matches!(refused, Err(LogError::CountsElsewhere(S))),
        "{refused:?}"
    );
    eventually("the counts", || {
        let leader = &cluster.up[&cluster.leader(N)];
        matches!(run.block_on(leader.take_counts(N)), Ok(true))
    });
    let again = &cluster.up[&cluster.leader(N)];
    assert!(!run.block_on(again.take_counts(N)).unwrap(), "twice");
    s(&|l| run.block_on(l.end_split(S, 8))).unwrap();

    let refused = give_up(S, 1);
    assert!(
        matches!(refused, Err(LogError::CountsElsewhere(S))),
        "{refused:?}"
    );
    assert!(give_up(N, 1).unwrap(), "the last reference");
    assert!(!give_up(N, CHUNKS - 1).unwrap(), "one of two");

    drop(cluster.up.remove(&3));
    cluster.start(3);
    cluster.up[&3]
        .create_child_shard(N, TENANT, S, Some(&cluster.peers[&3]))
        .unwrap();
    for node in NODES {
        let store = &cluster.up[&node];
        let count = |shard, n| {
            let row = cluster
                .rt
                .block_on(store.cluster_chunk_state_get(shard, TENANT, chunk(n)));
            row.unwrap().map(|r| (r.refcount, r.tombstoned))
        };
        eventually("the counts on every node", || {
            let gone = cluster.rt.block_on(store.counts(S)).unwrap().gone_to();
            gone == Some(N) && count(N, CHUNKS - 1) == Some((1, false))
        });
        assert_eq!(count(N, 1), Some((0, true)));
        for n in [0, 999, 1_000, 1_001, 2_000, used_twice - 1] {
            assert_eq!(count(N, n), Some((1, false)), "{n}");
        }
        assert_eq!(count(N, used_twice), Some((2, false)));
        let left = cluster.rt.block_on(store.cluster_chunk_state_iter(S));
        assert!(left.unwrap().is_empty());
        // Those that are given up do not count.
        let all = cluster.rt.block_on(store.cluster_chunk_state_iter(N));
        let all = all.unwrap();
        let living = all.iter().filter(|(_, _, row)| !row.tombstoned).count();
        assert!(living > 0 && living < all.len());
        let of = |shard, most| cluster.rt.block_on(store.living_chunk_rows(shard, most));
        assert_eq!([N, S].map(|s| of(s, all.len())), [Some(living), Some(0)]);
        assert_eq!(of(N, 1), Some(1), "it stops there");
    }
}
