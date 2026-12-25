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

use kiseki_common::ids::{NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_common::inline_store::InlineStore;
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_log::delta::OperationType;
use kiseki_log::error::LogError;
use kiseki_log::intent::{PerspectiveSeq, WriteIntent};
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
struct Bytes(std::sync::Mutex<BTreeMap<[u8; 32], Vec<u8>>>);

impl InlineStore for Bytes {
    fn put(&self, key: &[u8; 32], data: &[u8]) -> std::io::Result<bool> {
        Ok(self.0.lock().unwrap().insert(*key, data.to_vec()).is_none())
    }
    fn get(&self, key: &[u8; 32]) -> std::io::Result<Option<Vec<u8>>> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }
    fn delete(&self, key: &[u8; 32]) -> std::io::Result<bool> {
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
        cluster.up[&1].initialize_shard(S).unwrap();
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
        for (node, store) in &self.up {
            store.create_child_shard(N, TENANT, S, Some(&self.peers[node]));
        }
        self.up[&1].initialize_shard(N).unwrap();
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
    let _ = cluster.write(N, copy.clone());
    assert!(cluster.write(N, intent(N, 8, false)).is_err());
    eventually("the new shard's log", || cluster.log(2, N).len() >= 2);
    std::thread::sleep(Duration::from_secs(1));
    let born = cluster.log(2, N);
    assert_eq!((born[0].0, born[0].1), (cut + 1, OperationType::ShardBirth));
    assert!(born.iter().all(|(_, _, k)| *k != key(&copy)));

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
    cluster.up[&3].create_child_shard(N, TENANT, S, Some(&cluster.peers[&3]));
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
