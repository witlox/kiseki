//! ADR-047 Rev-3 on a real 3-voter durable shard: what a voter may vouch for
//! after a power loss, and the settled floor (`I-L16`, `I-V3`).
//!
//! Plain `#[test]` with an owned runtime, as in `intent_put_and_fan.rs`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::doc_markdown)]

#[path = "common/sealed.rs"]
mod common;
#[path = "common/ports.rs"]
mod ports;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kiseki_common::ids::{NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_log::delta::OperationType;
use kiseki_log::error::LogError;
use kiseki_log::intent::{FjallIntentStore, IntentStore, PerspectiveSeq, WriteIntent};
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::{
    AppendChunkAndDeltaRequest, AppendDeltaRequest, LogOps, ReadDeltasRequest,
};
use kiseki_log::RaftShardStore;

const SHARD: ShardId = ShardId(uuid::Uuid::from_u128(0x5e77_0001));
const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(0x5e77_0002));

fn now_ms() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    u64::try_from(now.as_millis()).unwrap()
}

/// A write named `key`, sequenced at `physical_ms`.
fn intent(physical_ms: u64, key: u8) -> WriteIntent {
    let hlc = HybridLogicalClock {
        physical_ms,
        logical: 0,
        node_id: NodeId(u64::from(key)),
    };
    WriteIntent {
        perspective_seq: PerspectiveSeq(hlc),
        idempotency_key: None,
        append: AppendChunkAndDeltaRequest {
            delta: AppendDeltaRequest {
                shard_id: SHARD,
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
                hashed_key: [key; 32],
                chunk_refs: vec![],
                payload: common::sealed(&[key]),
                has_inline_data: false,
            },
            new_chunks: vec![],
            inline_payloads: vec![],
        },
    }
}

/// The way to a node: while it is shut nobody gets to the node, which itself
/// gets to all others.
#[derive(Clone, Default)]
struct Door {
    shut: Arc<Mutex<bool>>,
    passing: Arc<Mutex<Vec<TcpStream>>>,
}

impl Door {
    /// From `outside` to `inside`.
    fn between(outside: &str, inside: String) -> Self {
        let door = Self::default();
        let (listener, here) = (TcpListener::bind(outside).unwrap(), door.clone());
        std::thread::spawn(move || {
            for came in listener.incoming().flatten() {
                let shut = here.shut.lock().unwrap();
                let Ok(on) = TcpStream::connect(&inside) else {
                    continue;
                };
                if *shut {
                    continue;
                }
                for (from, to) in [(&came, &on), (&on, &came)] {
                    let (mut from, mut to) = (from.try_clone().unwrap(), to.try_clone().unwrap());
                    std::thread::spawn(move || {
                        let _ = std::io::copy(&mut from, &mut to);
                        let _ = to.flush();
                        let _ = to.shutdown(Shutdown::Both);
                    });
                }
                here.passing.lock().unwrap().push(came);
            }
        });
        door
    }

    fn set_shut(&self, shut: bool) {
        *self.shut.lock().unwrap() = shut;
        if shut {
            for came in self.passing.lock().unwrap().drain(..) {
                let _ = came.shutdown(Shutdown::Both);
            }
        }
    }
}

struct Cluster {
    peers: BTreeMap<u64, String>,
    /// Where a node listens, if not where the others look for it.
    inside: BTreeMap<u64, String>,
    voters: u64,
    dirs: BTreeMap<u64, tempfile::TempDir>,
    up: BTreeMap<u64, RaftShardStore>,
    rt: tokio::runtime::Runtime,
}

impl Cluster {
    fn new(nodes: u64) -> Self {
        Self::with_learners(nodes, 0)
    }

    /// The nodes after the first `voters` are learners of the shard.
    fn with_learners(voters: u64, learners: u64) -> Self {
        Self::with_a_door(voters, learners, None).0
    }

    /// The others get to `node` through the door only.
    fn with_a_door(voters: u64, learners: u64, node: Option<u64>) -> (Self, Option<Door>) {
        let nodes = voters + learners;
        let ports = ports::find_ports(usize::try_from(nodes + 1).unwrap());
        let mut addrs = ports.iter().map(|port| format!("127.0.0.1:{port}"));
        let inside = addrs.next().unwrap();
        let peers: BTreeMap<u64, String> = (1..=nodes).zip(addrs).collect();
        let door = node.map(|node| Door::between(&peers[&node], inside.clone()));
        let mut cluster = Self {
            peers,
            inside: node.map(|node| (node, inside)).into_iter().collect(),
            voters,
            dirs: (1..=nodes)
                .map(|i| (i, tempfile::tempdir().unwrap()))
                .collect(),
            up: BTreeMap::new(),
            rt: tokio::runtime::Runtime::new().unwrap(),
        };
        (1..=nodes).for_each(|i| cluster.start(i));
        cluster.up[&1].initialize_shard(SHARD).unwrap();
        (cluster, door)
    }

    fn start(&mut self, node: u64) {
        let dir = Some(self.dirs[&node].path().to_path_buf());
        let store = RaftShardStore::new(node, self.peers.clone(), dir);
        store.set_shard_voters(SHARD, (1..=self.voters).collect());
        let addr = self.inside.get(&node).unwrap_or(&self.peers[&node]);
        store.create_shard(
            SHARD,
            TENANT,
            NodeId(node),
            ShardConfig::default(),
            Some(addr),
        );
        self.up.insert(node, store);
    }

    fn stop(&mut self, node: u64) {
        drop(self.up.remove(&node));
    }

    /// Stop a node the way a machine without power does: it takes
    /// connections, or seems to, and answers nothing, until the listener is
    /// dropped.
    fn silence(&mut self, node: u64) -> std::net::TcpListener {
        self.stop(node);
        std::net::TcpListener::bind(&self.peers[&node]).unwrap()
    }

    fn intents(&self, node: u64) -> PathBuf {
        self.dirs[&node]
            .path()
            .join(SHARD.0.to_string())
            .join("intents")
    }

    /// A stopped node's machine lost power, and with it its last intents. What
    /// is left is the voter's record of an earlier boot (its first 16 bytes),
    /// without the mark of a clean stop (the next one).
    fn lose_intents(&self, node: u64) {
        let path = self.intents(node);
        std::fs::remove_dir_all(&path).unwrap();
        let record = path.with_extension("voter");
        let mut bytes = std::fs::read(&record).unwrap();
        assert_eq!(bytes[16], 1, "the node was stopped cleanly");
        bytes[0] ^= 1;
        bytes[16] = 0;
        std::fs::write(&record, bytes).unwrap();
    }

    fn leader(&self) -> u64 {
        let any = self.up.values().next().unwrap();
        let mut leader = None;
        eventually("a leader", || {
            leader = any.membership_view(SHARD).unwrap().leader;
            leader.is_some_and(|l| self.up.contains_key(&l))
        });
        leader.unwrap()
    }

    fn write(&self, node: u64, write: WriteIntent) -> Result<(), LogError> {
        let store = &self.up[&node];
        self.rt.block_on(store.put_intent_and_fan(SHARD, write))
    }

    fn barrier(&self) -> Result<SequenceNumber, LogError> {
        let (_, any) = self.up.first_key_value().unwrap();
        self.rt.block_on(any.posix_read_barrier(SHARD))
    }

    fn rights_barrier(&self, key: u8) -> Result<SequenceNumber, LogError> {
        let (_, any) = self.up.first_key_value().unwrap();
        self.rt.block_on(any.rights_barrier(SHARD, &[[key; 32]]))
    }

    /// By which position `node` knows what the log does with `write`.
    fn decided(&self, node: u64, write: &WriteIntent) -> Option<SequenceNumber> {
        let asked = self.up[&node].settled_at(SHARD, write.perspective_seq);
        self.rt.block_on(asked).unwrap()
    }

    /// How often each key is in the log of `node`, in the log's order.
    fn log(&self, node: u64) -> Vec<u8> {
        let all = ReadDeltasRequest {
            shard_id: SHARD,
            from: SequenceNumber(1),
            to: SequenceNumber(u64::MAX),
        };
        let deltas = self.rt.block_on(self.up[&node].read_deltas(all)).unwrap();
        deltas.iter().map(|d| d.header.hashed_key[0]).collect()
    }
}

fn eventually(what: &str, mut holds: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !holds() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// I-V3, I-V5: an acknowledged write is on B and C. B loses power before it
/// synced the intent, and C is cut off. No barrier may be given until C is
/// back: A and B are enough to answer, and neither knows of the write.
#[test]
#[ignore = "slow: 3-node Raft with restarts"]
fn a_barrier_does_not_count_a_voter_that_lost_its_last_writes() {
    let mut cluster = Cluster::new(3);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    cluster.stop(2);
    cluster.stop(3);
    let held = FjallIntentStore::open(&cluster.intents(3)).unwrap();
    held.put(intent(now_ms(), 2)).unwrap();
    held.flush().unwrap();
    drop(held);
    cluster.lose_intents(2);

    cluster.start(2);
    let until = Instant::now() + Duration::from_secs(20);
    while Instant::now() < until {
        let given = cluster.barrier();
        assert!(given.is_err(), "a barrier missed the write: {given:?}");
        // ADR-059 D7: nor does the one for the name of the write.
        let given = cluster.rights_barrier(2);
        assert!(given.is_err(), "a barrier missed the write: {given:?}");
    }

    cluster.start(3);
    eventually("a barrier with all three", || {
        cluster.rights_barrier(2).is_ok() && cluster.barrier().is_ok()
    });
    assert_eq!(cluster.log(1), [1, 2]);

    // The log has what B lost, so B counts again, without C.
    std::thread::sleep(Duration::from_secs(12));
    cluster.stop(3);
    eventually("a barrier without C", || cluster.barrier().is_ok());
}

/// ADR-059 D7: every write asks for a rights barrier. It has what the voters
/// have acknowledged and the leader has not heard of, and a voter that hangs
/// does not hold it up.
#[test]
#[ignore = "slow: 3-node Raft"]
fn a_rights_barrier_asks_the_voters_and_waits_for_no_more_than_it_needs() {
    let mut cluster = Cluster::new(3);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    eventually("a barrier", || cluster.rights_barrier(1).is_ok());
    let leader = cluster.leader();
    for round in 0..3 {
        // The leader's hop failed, and the two others made up the quorum.
        let missed = intent(now_ms(), 10 + round);
        for follower in (1..=3).filter(|n| *n != leader) {
            let held = cluster.up[&follower].intent_store(SHARD).unwrap();
            let held = cluster.rt.block_on(held.submit_batch(vec![missed.clone()]));
            assert!(held.unwrap()[0].is_held());
        }
        let at = cluster.rights_barrier(10 + round).unwrap();
        let by = cluster.decided(leader, &missed);
        assert!(by.is_some_and(|by| by <= at), "{by:?} is not by {at:?}");
    }

    let _silent = cluster.silence((1..=3).find(|n| *n != leader).unwrap());
    eventually("a barrier without a voter", || {
        cluster.rights_barrier(2).is_ok()
    });
    let took = (0..20).filter_map(|_| {
        let start = Instant::now();
        cluster.rights_barrier(2).ok().map(|_| start.elapsed())
    });
    let least = took.min().unwrap();
    assert!(least < Duration::from_millis(150), "it waited {least:?}");
}

/// I-L16: a write enters the log once however late it is sent again, and one
/// the settled floor has passed is refused.
#[test]
#[ignore = "slow: waits for the settled floor, 10 s behind the clocks"]
fn a_write_enters_the_log_once_and_none_below_the_floor() {
    let cluster = Cluster::new(3);
    let first = intent(now_ms(), 1);
    eventually("a write", || cluster.write(1, first.clone()).is_ok());
    for node in 1..=3 {
        cluster.write(node, first.clone()).unwrap();
    }
    // ADR-047 R3-6: each node says when the log has decided on a write.
    let late = intent(first.perspective_seq.0.physical_ms, 2);
    eventually("the write in every log", || {
        (1..=3).all(|node| cluster.decided(node, &first) == Some(SequenceNumber(1)))
    });
    assert_eq!(cluster.decided(2, &late), None);
    let store = cluster.up[&2].intent_store(SHARD).unwrap();
    eventually("the floor", || {
        cluster
            .up
            .values()
            .all(|s| s.settled_ms() > first.perspective_seq.0.physical_ms + 10_000)
    });
    for node in 1..=3 {
        cluster.write(node, first.clone()).unwrap_err();
        cluster.write(node, late.clone()).unwrap_err();
        assert_eq!(cluster.decided(node, &late), Some(SequenceNumber(1)));
        cluster
            .write(node, intent(now_ms() + 60_000, 3))
            .unwrap_err();
    }
    cluster.write(3, intent(now_ms(), 4)).unwrap();
    // A restore is not an acknowledgement. What it brings back does not enter
    // the log, and does not hold up a barrier.
    store.put(first).unwrap();
    cluster.barrier().unwrap();
    eventually("the store is pruned", || store.pending_len().unwrap() == 0);
    // Two other voters are enough for the write, so node 2 can be behind.
    eventually("node 2 has the write", || cluster.log(2).contains(&4));
    assert_eq!(cluster.log(2), [1, 4]);
}

/// @lemma I-L16 (ADR-047 R3-6). No voter has the write, and nothing else is
/// written: the log decides on it only because a node says that nobody will
/// send it again. That node is a learner, whose own intents no leader sees.
#[test]
#[ignore = "slow: waits for the settled floor, 10 s behind the clocks"]
fn a_write_given_up_is_decided_on_an_idle_shard() {
    let cluster = Cluster::with_learners(3, 1);
    let first = intent(now_ms(), 1);
    eventually("a write", || cluster.write(1, first.clone()).is_ok());
    eventually(
        "the floor has passed it, and there is nothing to settle",
        || cluster.up[&4].settled_ms() > first.perspective_seq.0.physical_ms + 10_000,
    );
    let lost = intent(now_ms(), 2);
    eventually("the lost write is decided", || {
        let up = &cluster.up[&4];
        cluster.rt.block_on(up.give_up(SHARD, lost.perspective_seq));
        cluster.decided(4, &lost).is_some()
    });
    cluster.write(4, lost).unwrap_err();
    // A clock that is an hour ahead: this holds up nobody's writes.
    let ahead = intent(now_ms() + 3_600_000, 3).perspective_seq;
    for up in cluster.up.values() {
        cluster.rt.block_on(up.give_up(SHARD, ahead));
    }
    std::thread::sleep(Duration::from_secs(12));
    for node in 1..=4 {
        let write = intent(now_ms(), 3 + u8::try_from(node).unwrap());
        cluster.write(node, write).unwrap();
    }
}

/// A drain leaves a shard three voters, however many it began with. It still
/// takes writes then with one of them down.
#[test]
#[ignore = "slow: 5-node Raft with two membership changes"]
fn a_shard_that_shrank_to_three_voters_takes_writes_with_one_down() {
    let mut cluster = Cluster::new(5);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let leader = cluster.leader();
    let mut others = (1..=5).filter(|n| *n != leader);
    for gone in others.by_ref().take(2) {
        eventually("a removal", || {
            let store = &cluster.up[&leader];
            let removed = cluster
                .rt
                .block_on(store.seal_and_remove_member(SHARD, gone));
            removed.is_ok()
        });
        cluster.stop(gone);
    }
    cluster.stop(others.next().unwrap());
    eventually("a write with one of three down", || {
        cluster.write(leader, intent(now_ms(), 2)).is_ok()
    });
}

/// A leader that is told to stop acknowledges nothing, but the others still
/// do, and it incorporates their writes until its process ends.
#[test]
#[ignore = "slow: 3-node Raft"]
fn a_stopping_leader_still_incorporates_what_the_others_acknowledge() {
    let cluster = Cluster::new(3);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let leader = cluster.leader();
    let other = (1..=3).find(|n| *n != leader).unwrap();
    cluster.up[&leader].stop_acks();
    cluster.write(other, intent(now_ms(), 2)).unwrap();
    eventually("a barrier", || cluster.barrier().is_ok());
    assert_eq!(cluster.leader(), leader, "the test needs the same leader");
    assert_eq!(cluster.log(leader), [1, 2]);
}

/// A shard with fewer voters than `KISEKI_MIN_ACKS` refuses writes, and the
/// setting can still be corrected.
#[test]
#[ignore = "slow: 3-node Raft with a restart; sets the environment"]
fn min_acks_is_not_fixed_before_the_shard_has_the_voters() {
    std::env::set_var("KISEKI_MIN_ACKS", "4");
    let mut cluster = Cluster::new(3);
    cluster.leader();
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(cluster.up[&1].shard_min_acks(SHARD), None);
    cluster.write(1, intent(now_ms(), 1)).unwrap_err();
    std::env::remove_var("KISEKI_MIN_ACKS");
    for node in 1..=3 {
        cluster.stop(node);
        cluster.start(node);
    }
    eventually("a write", || cluster.write(1, intent(now_ms(), 2)).is_ok());
    assert_eq!(cluster.up[&1].shard_min_acks(SHARD), Some(2));
}

/// ADR-047 R3-9: node D dies with a write that it and B acknowledged, and that
/// the leader never got. D is removed all the same, the write is in the log
/// first, and a copy of D counts no more when it comes back.
#[test]
#[ignore = "slow: 4-node Raft with a membership change"]
fn a_dead_voter_is_removed_and_its_writes_stay() {
    let mut cluster = Cluster::new(4);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let leader = cluster.leader();
    let others: Vec<u64> = (1..=4).filter(|n| *n != leader).collect();
    let (dead, b, c) = (others[0], others[1], others[2]);
    let acknowledged = intent(now_ms(), 2);
    for node in [dead, b] {
        let store = cluster.up[&node].intent_store(SHARD).unwrap();
        store.put(acknowledged.clone()).unwrap();
    }
    let silent = cluster.silence(dead);

    let remove = |cluster: &Cluster| {
        let store = &cluster.up[&leader];
        let removal = store.seal_and_remove_member(SHARD, dead);
        cluster.rt.block_on(removal)
    };
    // C does not answer: what it and D held would be unknown.
    // And nobody fences D then: its copies may be needed.
    let draining = [dead].into();
    cluster.up[&leader].set_draining_nodes(draining);
    let fenced = |cluster: &Cluster, node| {
        let store = cluster.up[&node].intent_store(SHARD).unwrap();
        store.fenced()
    };
    cluster.stop(c);
    remove(&cluster).unwrap_err();
    assert_eq!([leader, b].map(|n| fenced(&cluster, n)), [[0; 0]; 2]);
    cluster.start(c);
    eventually("the removal", || remove(&cluster).is_ok());
    let view = cluster.up[&leader].membership_view(SHARD).unwrap();
    assert_eq!(view.voters, [leader, b, c].into());
    assert_eq!(cluster.log(leader), [1, 2]);
    // The fence outlives a voter's intent disk.
    cluster.stop(b);
    cluster.lose_intents(b);
    cluster.start(b);
    for node in [leader, b, c] {
        assert_eq!(fenced(&cluster, node), [dead], "node {node}");
    }

    cluster.stop(c);
    eventually("a write without D and C", || {
        cluster.write(leader, intent(now_ms(), 3)).is_ok()
    });
    // D still takes itself for a voter. Its own copy does not count.
    drop(silent);
    cluster.start(dead);
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        cluster.write(dead, intent(now_ms(), 4)).unwrap_err();
    }
}

/// ADR-047 R3-13: node 3 hears nothing from the others, and they make a fourth
/// node a voter. By the three voters that node 3 knows, its own copy and one more
/// are enough; by the four of now they are not. The others say so.
#[test]
#[ignore = "slow: 4-node Raft with a membership change"]
fn a_node_that_does_not_know_the_voters_acknowledges_nothing() {
    let (cluster, door) = Cluster::with_a_door(3, 1, Some(3));
    let door = door.unwrap();
    eventually("a first write", || {
        cluster.write(3, intent(now_ms(), 1)).is_ok()
    });
    eventually("another leader", || {
        let leader = cluster.leader();
        leader != 3 || {
            let moved = cluster.up[&3].transfer_leader(SHARD, 1);
            let _ = cluster.rt.block_on(moved);
            false
        }
    });
    let voters = |node: u64| cluster.up[&node].membership_view(SHARD).unwrap().voters;
    door.set_shut(true);
    eventually("a fourth voter", || {
        let promote = cluster.up[&cluster.leader()].promote_learner(SHARD, 4);
        cluster.rt.block_on(promote).is_ok()
    });
    assert_eq!(voters(1), (1..=4).collect());
    assert_eq!(voters(3), (1..=3).collect());
    let refused = cluster.write(3, intent(now_ms(), 2)).unwrap_err();
    assert!(matches!(refused, LogError::QuorumLost(_)), "{refused:?}");
    eventually("the others took it all the same", || {
        cluster.log(cluster.leader()).contains(&2)
    });

    door.set_shut(false);
    eventually("a write by the voters of now", || {
        cluster.write(3, intent(now_ms(), 3)).is_ok()
    });
    assert_eq!(voters(3), (1..=4).collect());
}

/// One machine without power does not stop the reads that need a barrier.
#[test]
#[ignore = "slow: 3-node Raft"]
fn a_barrier_does_not_wait_for_a_silent_voter() {
    let mut cluster = Cluster::new(3);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let leader = cluster.leader();
    let _silent = cluster.silence((1..=3).find(|n| *n != leader).unwrap());
    eventually("a barrier", || {
        let barrier = cluster.up[&leader].posix_read_barrier(SHARD);
        cluster.rt.block_on(barrier).is_ok()
    });
    let start = Instant::now();
    for _ in 0..5 {
        let barrier = cluster.up[&leader].posix_read_barrier(SHARD);
        cluster.rt.block_on(barrier).unwrap();
    }
    assert!(start.elapsed() < Duration::from_secs(5));
}

/// Every POSIX read waits for a barrier (I-V3), and a mount asks one for each
/// part of a path. None waits for the supervisor's next tick, 50 ms away.
///
/// With a write that has to get into the log first, it takes as long as the
/// disks do, so that is printed and not judged.
#[test]
#[ignore = "slow: 3-node Raft"]
fn a_barrier_does_not_wait_for_the_tick() {
    let cluster = Cluster::new(3);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let leader = cluster.leader();
    eventually("a barrier", || {
        let barrier = cluster.up[&leader].posix_read_barrier(SHARD);
        cluster.rt.block_on(barrier).is_ok()
    });
    let median = |pending: bool| {
        let mut took: Vec<Duration> = (0..41)
            .map(|n| {
                if pending {
                    cluster.write(leader, intent(now_ms(), 10 + n)).unwrap();
                }
                let start = Instant::now();
                let barrier = cluster.up[&leader].posix_read_barrier(SHARD);
                cluster.rt.block_on(barrier).unwrap();
                start.elapsed()
            })
            .collect();
        took.sort_unstable();
        took[20]
    };
    let nothing_pending = median(false);
    eprintln!(
        "nothing pending: {nothing_pending:?}, a write pending: {:?}",
        median(true)
    );
    assert!(
        nothing_pending < Duration::from_millis(25),
        "{nothing_pending:?}"
    );
}

/// ADR-047 R3-9: a voter that is fenced and not removed counts again soon.
#[test]
#[ignore = "slow: 3-node Raft, waits for the leader's pull"]
fn the_fence_of_a_voter_that_stays_is_lifted() {
    let cluster = Cluster::new(3);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let leader = cluster.leader();
    let stores = [1, 2, 3].map(|n| cluster.up[&n].intent_store(SHARD).unwrap());
    let gone = (1..=3).find(|n| *n != leader).unwrap();
    for store in &stores {
        let stamp = kiseki_log::fence::FenceStamp::default();
        let order = kiseki_log::fence::FenceOrder {
            node: gone,
            stamp,
            fenced: true,
        };
        store.set_fence(order).unwrap();
        assert_eq!(store.fenced(), [gone]);
    }
    eventually("the fences are lifted", || {
        stores.iter().all(|s| s.fenced().is_empty())
    });
}

/// A change of the members is made in two steps. Who asked for it stops waiting
/// after the first, because a voter is away: the shard must not stay between
/// the two.
#[test]
#[ignore = "slow: 3-node Raft with restarts"]
fn a_half_made_change_is_finished() {
    let mut cluster = Cluster::new(3);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let leader = cluster.leader();
    let mut others = (1..=3).filter(|node| *node != leader);
    let (away, joins) = (others.next().unwrap(), others.next().unwrap());
    let view = |cluster: &Cluster| cluster.up[&leader].membership_view(SHARD).unwrap();
    let remove = cluster.up[&leader].seal_and_remove_member(SHARD, joins);
    cluster.rt.block_on(remove).unwrap();
    eventually("it is a learner that has all", || {
        let now = view(&cluster);
        now.learners.contains(&joins) && now.matched.get(&joins) >= Some(&now.committed)
    });
    cluster.stop(away);
    let promote = cluster.up[&leader].promote_learner(SHARD, joins);
    let within = Duration::from_secs(2);
    let promoted = cluster
        .rt
        .block_on(async { tokio::time::timeout(within, promote).await });
    assert!(promoted.is_err(), "it needs the voter that is away");
    cluster.start(away);
    let finish = |node: u64| {
        let finished = cluster.up[&node].finish_change(SHARD);
        cluster.rt.block_on(finished)
    };
    eventually("the change is finished", || {
        (1..=3).any(|node| matches!(finish(node), Ok(true)))
    });
    eventually("nothing is left to finish", || {
        (1..=3).all(|node| matches!(finish(node), Ok(false)))
    });
    assert_eq!(view(&cluster).voters, (1..=3).collect());
}

/// I-L2: two of three voters have a write in their log, and one of these two
/// loses its disk. The third voter does not have the write, and must not lead
/// with the vote of the empty one, which the shard then takes in again.
#[test]
#[ignore = "slow: 3-node Raft with restarts"]
fn an_acknowledged_write_outlives_one_lost_disk() {
    let mut cluster = Cluster::new(3);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let lost = cluster.leader();
    eventually("it is everywhere", || {
        (1..=3).all(|node| cluster.log(node) == [1])
    });
    let mut others = (1..=3).filter(|node| *node != lost);
    let (lags, keeps) = (others.next().unwrap(), others.next().unwrap());

    cluster.stop(lags);
    let second = intent(now_ms(), 2);
    let sent_ms = second.perspective_seq.0.physical_ms;
    cluster.write(lost, second).unwrap();
    eventually("two of three voters have it", || {
        [lost, keeps].iter().all(|n| cluster.log(*n) == [1, 2])
    });
    cluster.stop(keeps);
    cluster.stop(lost);
    cluster.dirs.insert(lost, tempfile::tempdir().unwrap());
    cluster.start(lags);
    cluster.start(lost);
    let view = |cluster: &Cluster, node: u64| cluster.up[&node].membership_view(SHARD).unwrap();
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(100));
        let leader = view(&cluster, lags).leader;
        assert_ne!(leader, Some(lags), "with an empty vote");
    }
    // Nor does it take an intent, or answer for those it had.
    let addr = &cluster.peers[&lost];
    let asked = kiseki_log::intent_sync::fetch_consumer_positions(addr, SHARD, None);
    cluster.rt.block_on(asked).unwrap_err();

    cluster.start(keeps);
    eventually("the one that has it leads", || {
        view(&cluster, keeps).leader == Some(keeps)
    });
    let store = &cluster.up[&keeps];
    eventually("there is nothing left to settle", || {
        store.settled_ms() > sent_ms + 10_000
    });
    eventually("the loss is seen", || {
        store.lost_members(SHARD) == [lost].into()
    });
    // What the drain driver does, here and below.
    let remove = store.seal_and_remove_member(SHARD, lost);
    cluster.rt.block_on(remove).unwrap();
    assert_eq!(view(&cluster, keeps).voters, [lags, keeps].into());
    eventually("it votes again", || {
        if !matches!(cluster.rt.block_on(store.finish_change(SHARD)), Ok(false)) {
            return false;
        }
        let now = view(&cluster, keeps);
        if now.learners.contains(&lost) && now.matched.get(&lost) >= Some(&now.committed) {
            let _ = cluster.rt.block_on(store.promote_learner(SHARD, lost));
        }
        now.voters == (1..=3).collect()
    });
    assert_eq!(store.lost_members(SHARD), [].into());
    for node in 1..=3 {
        eventually("the write is everywhere", || cluster.log(node) == [1, 2]);
    }
    // Its new disk counts once it has promised the floor, on a shard that has
    // nothing left to settle too.
    eventually("its copies count again", || {
        let holds = |node: u64| cluster.up[&node].intent_store(SHARD).unwrap();
        let view = cluster.rt.block_on(holds(lost).view(None)).unwrap();
        view.loss.is_none() && (1..=3).all(|node| holds(node).fenced().is_empty())
    });
    cluster.stop(lags);
    eventually("a write that needs its copy", || {
        cluster.write(keeps, intent(now_ms(), 3)).is_ok()
    });
    eventually("it has that write", || {
        cluster.log(lost).starts_with(&[1, 2, 3])
    });
}
