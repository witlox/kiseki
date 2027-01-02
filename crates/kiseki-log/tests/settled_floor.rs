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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kiseki_common::ids::{NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_log::delta::OperationType;
use kiseki_log::error::LogError;
use kiseki_log::fence::FenceStamp;
use kiseki_log::intent::{FjallIntentStore, IntentStore, PerspectiveSeq, WriteIntent};
use kiseki_log::leases::{AskedLease, Holder, LeaseAnswer, LeaseChange, LeaseProof, LeasedFile};
use kiseki_log::pins::{AskedPin, PinAnswer, PinCall, PinEntry, PinId};
use kiseki_log::raft_shard_store::{Approval, Away, LeaseCall, LeaseHooks, LeaseSaid, NotForced};
use kiseki_log::round::Missing;
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::{
    AppendChunkAndDeltaRequest, AppendDeltaRequest, LogOps, ReadDeltasRequest, HYDRATOR_CONSUMER,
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
        // Every file is here: the log does not know them.
        store.set_lease_hooks(LeaseHooks {
            files_here: Arc::new(|_, _, _| Box::pin(async { Ok(true) })),
            drains_for: Arc::new(|| None),
        });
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

    fn pin_call(&self, node: u64, call: PinCall) -> Result<PinAnswer, LogError> {
        self.rt.block_on(self.up[&node].pin_call(SHARD, call))
    }

    fn lease_call(&self, node: u64, call: LeaseCall) -> Result<LeaseSaid, LogError> {
        self.rt.block_on(self.up[&node].lease_call(SHARD, call))
    }

    /// A pin made through `node`.
    fn pin(&self, node: u64, id: u128, ttl: Duration) -> PinEntry {
        let asked = AskedPin {
            id: PinId::from_u128(id),
            tenant: TENANT,
            namespace: kiseki_common::ids::NamespaceId(uuid::Uuid::from_u128(1)),
            ttl_ms: u64::try_from(ttl.as_millis()).unwrap(),
        };
        match self.pin_call(node, PinCall::Make(asked)) {
            Ok(PinAnswer::Made(Some(pin))) => pin,
            other => panic!("{other:?}"),
        }
    }

    /// The pins that the leader confirms to `node`.
    fn confirmed(&self, node: u64) -> Option<Vec<u128>> {
        match self.pin_call(node, PinCall::Look) {
            Ok(PinAnswer::There(ids)) => Some(ids.iter().map(PinId::as_u128).collect()),
            _ => None,
        }
    }

    fn pins_at(&self, node: u64) -> Vec<PinEntry> {
        let pins = self.rt.block_on(self.up[&node].pins_here(SHARD));
        pins.unwrap()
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

/// I-V4 (ADR-060): a pin made at any node has every write that was acknowledged before, the
/// leader confirms it to every node, and a leader that dies ends it neither early nor never.
#[test]
#[ignore = "slow: a pin's time passes, and a leader is stopped"]
fn a_pin_has_what_was_acknowledged_and_outlives_the_leader() {
    let mut cluster = Cluster::new(3);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    eventually("a barrier", || cluster.barrier().is_ok());
    let leader = cluster.leader();
    let follower = (1..=3).find(|n| *n != leader).unwrap();
    // The two others have acknowledged a write that the leader has not heard of.
    let missed = intent(now_ms(), 2);
    for node in (1..=3).filter(|n| *n != leader) {
        let held = cluster.up[&node].intent_store(SHARD).unwrap();
        let held = cluster.rt.block_on(held.submit_batch(vec![missed.clone()]));
        assert!(held.unwrap()[0].is_held());
    }
    let hour = Duration::from_secs(3600);
    let kept = cluster.pin(follower, 1, hour);
    let by = cluster.decided(leader, &missed);
    assert!(by.is_some_and(|by| by <= kept.position), "{by:?}");
    assert_eq!(kept.asked.ttl_ms, 300_000);

    let ttl = Duration::from_secs(20);
    let before = Instant::now();
    let short = cluster.pin(leader, 2, ttl);
    for node in 1..=3 {
        assert_eq!(cluster.confirmed(node), Some(vec![1, 2]));
        eventually("the pin at every node", || {
            cluster.pins_at(node) == [kept.clone(), short.clone()]
        });
    }
    // Its age is on the way.
    std::thread::sleep(Duration::from_secs(8));
    cluster.stop(leader);
    let ended = |id| {
        let said = cluster.confirmed(follower);
        said.is_some_and(|there| !there.contains(&id))
    };
    eventually("its end", || ended(2));
    let took = before.elapsed();
    assert!(took >= ttl, "it ended after {took:?}");
    assert!(took < ttl + Duration::from_secs(25), "it took {took:?}");

    let id = PinId::from_u128(1);
    let theirs = OrgId(uuid::Uuid::from_u128(9));
    let release = |tenant| cluster.pin_call(follower, PinCall::Release { tenant, id });
    assert!(matches!(release(theirs), Ok(PinAnswer::Released)));
    assert_eq!(cluster.confirmed(follower), Some(vec![1]));
    assert!(matches!(release(TENANT), Ok(PinAnswer::Released)));
    assert_eq!(cluster.confirmed(follower), Some(vec![]));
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
            .all(|s| s.settled_ms() >= first.perspective_seq.0.physical_ms + 10_000)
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
        || cluster.up[&4].settled_ms() >= first.perspective_seq.0.physical_ms + 10_000,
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

/// ADR-030: whoever frees what no row names asks first whether a write from before can still come. A
/// node that was away brings one that nobody acknowledged: it gets into the log, however old it is,
/// unless the others have decided meanwhile. Nothing else is written.
#[test]
#[ignore = "slow: 3-node Raft with restarts, waits for the settled floor"]
fn an_old_write_gets_in_until_the_shard_has_decided() {
    let mut cluster = Cluster::new(3);
    let first = intent(now_ms(), 1);
    eventually("a write", || cluster.write(1, first.clone()).is_ok());
    eventually("nothing is left to settle", || {
        cluster.up[&1].settled_ms() >= first.perspective_seq.0.physical_ms + 10_000
    });
    let away_with = |cluster: &mut Cluster, key: u8| {
        cluster.stop(3);
        let held = FjallIntentStore::open(&cluster.intents(3)).unwrap();
        held.put(intent(now_ms(), key)).unwrap();
        held.flush().unwrap();
    };

    away_with(&mut cluster, 2);
    // Longer than a time that is settled needs.
    std::thread::sleep(Duration::from_secs(15));
    cluster.start(3);
    eventually("the old write is in", || cluster.log(1) == [1, 2]);

    away_with(&mut cluster, 3);
    let until = now_ms();
    let decided = |cluster: &Cluster, node: u64| {
        let asked = cluster.up[&node].is_decided_up_to(SHARD, until);
        cluster.rt.block_on(asked).unwrap()
    };
    assert!(!decided(&cluster, 1), "it takes 10 s");
    eventually("two of three decide", || {
        decided(&cluster, 1) && decided(&cluster, 2)
    });
    cluster.start(3);
    eventually("node 3 has it too", || decided(&cluster, 3));
    eventually("a barrier", || cluster.barrier().is_ok());
    std::thread::sleep(Duration::from_secs(5));
    for node in 1..=3 {
        assert_eq!(cluster.log(node), [1, 2]);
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

/// ADR-047 R3-9: a drain that is given up leaves voters sealed, the leader too if it was one.
/// Clients still write through such a node: the others hold the write. And it acknowledges again
/// once the leader sees that it stays, not before.
#[test]
#[ignore = "slow: 3-node Raft"]
fn a_sealed_voter_that_stays_takes_writes_and_acknowledges_again() {
    let mut cluster = Cluster::new(3);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let leader = cluster.leader();
    let others: Vec<u64> = (1..=3).filter(|n| *n != leader).collect();
    let (stays, other) = (others[0], others[1]);
    let is_sealed = |cluster: &Cluster, node: u64| {
        let store = cluster.up[&node].intent_store(SHARD).unwrap();
        cluster.rt.block_on(store.view(None)).unwrap().sealed
    };
    let drains = |cluster: &Cluster, nodes: &[u64]| {
        for store in cluster.up.values() {
            store.set_draining_nodes(nodes.iter().copied().collect());
        }
    };
    for (key, node) in [(2, stays), (3, leader)] {
        drains(&cluster, &[node]);
        let store = cluster.up[&node].intent_store(SHARD).unwrap();
        let seal = store.seal_and_view(Some(FenceStamp::default()));
        cluster.rt.block_on(seal).unwrap();
        cluster.write(node, intent(now_ms(), key)).unwrap();
        // Several pulls of the leader.
        std::thread::sleep(Duration::from_secs(5));
        assert!(is_sealed(&cluster, node), "it drains");
        drains(&cluster, &[]);
        eventually("the seal is lifted", || !is_sealed(&cluster, node));
    }

    // With the other one down each of these two is needed for every copy.
    cluster.stop(other);
    for (key, node) in [(4, stays), (5, leader)] {
        eventually("a write with the two that were sealed", || {
            cluster.write(node, intent(now_ms(), key)).is_ok()
        });
    }
}

/// The same after a removal that got as far as the seal: of the others one is silent and one may
/// have lost writes. Once the seal is lifted the view that the voter gave then stands for it no more:
/// it has a write since, and no barrier is given while nobody can say so.
#[test]
#[ignore = "slow: 4-node Raft with restarts"]
fn a_removal_that_fails_after_the_seal_leaves_a_voter_that_counts() {
    let mut cluster = Cluster::new(4);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let leader = cluster.leader();
    let others: Vec<u64> = (1..=4).filter(|n| *n != leader).collect();
    let (stays, unsure, silent) = (others[0], others[1], others[2]);
    cluster.stop(unsure);
    cluster.lose_intents(unsure);
    cluster.stop(silent);
    cluster.start(unsure);
    eventually("the leader has them again", || {
        cluster.write(leader, intent(now_ms(), 2)).is_ok()
    });

    let is_sealed = |cluster: &Cluster| {
        let store = cluster.up[&stays].intent_store(SHARD).unwrap();
        cluster.rt.block_on(store.view(None)).unwrap().sealed
    };
    cluster.up[&leader].set_draining_nodes([stays].into());
    let store = &cluster.up[&leader];
    let removal = store.seal_and_remove_member(SHARD, stays);
    cluster.rt.block_on(removal).unwrap_err();
    assert!(is_sealed(&cluster), "the test needs a removal that seals");
    cluster.up[&leader].set_draining_nodes([].into());
    eventually("the seal is lifted", || !is_sealed(&cluster));

    eventually("a write through it", || {
        cluster.write(stays, intent(now_ms(), 3)).is_ok()
    });
    // `unsure` may have had this one and lost it.
    cluster.stop(stays);
    let held = FjallIntentStore::open(&cluster.intents(stays)).unwrap();
    held.put(intent(now_ms(), 4)).unwrap();
    held.flush().unwrap();
    drop(held);
    cluster.start(silent);
    let until = Instant::now() + Duration::from_secs(15);
    while Instant::now() < until {
        let store = &cluster.up[&cluster.leader()];
        let given = cluster.rt.block_on(store.posix_read_barrier(SHARD));
        assert!(given.is_err(), "a barrier missed the write: {given:?}");
    }
    cluster.start(stays);
    eventually("a barrier", || cluster.barrier().is_ok());
    let leader = cluster.leader();
    assert!(cluster.log(leader).contains(&4), "the write is in the log");
}

/// ADR-030, "votes leave slow disks": a voter that gives up its vote stays a member, and clients
/// write through it. What it alone had acknowledged with one that is gone is in the log. It
/// acknowledges again when it has a vote again.
#[test]
#[ignore = "slow: 4-node Raft"]
fn who_gives_up_its_vote_goes_on_as_a_learner() {
    let mut cluster = Cluster::with_learners(3, 1);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let leader = cluster.leader();
    let gives = (1..=3).find(|n| *n != leader).unwrap();
    let view = |cluster: &Cluster| cluster.up[&leader].membership_view(SHARD).unwrap();
    let is_sealed = |cluster: &Cluster, node: u64| {
        let store = cluster.up[&node].intent_store(SHARD).unwrap();
        cluster.rt.block_on(store.view(None)).unwrap().sealed
    };
    let take = |cluster: &Cluster| {
        let taken = cluster.up[&leader].take_vote(SHARD, gives);
        cluster.rt.block_on(taken)
    };
    eventually("the learner has a vote", || {
        let promoted = cluster.up[&leader].promote_learner(SHARD, 4);
        cluster.rt.block_on(promoted).is_ok()
    });
    let held = cluster.up[&gives].intent_store(SHARD).unwrap();
    let put = held.submit_batch(vec![intent(now_ms(), 2)]);
    cluster.rt.block_on(put).unwrap();

    eventually("it gives up its vote", || take(&cluster).is_ok());
    assert!(
        cluster.log(leader).contains(&2),
        "what it had is in the log"
    );
    let now = view(&cluster);
    assert!(
        !now.voters.contains(&gives) && now.learners.contains(&gives),
        "{now:?}"
    );
    assert!(is_sealed(&cluster, gives));
    take(&cluster).unwrap();
    assert!(
        view(&cluster).learners.contains(&gives),
        "asked twice, it still is one"
    );
    eventually("a client writes through it", || {
        cluster.write(gives, intent(now_ms(), 3)).is_ok()
    });

    eventually("it has a vote again", || {
        let promoted = cluster.up[&leader].promote_learner(SHARD, gives);
        cluster.rt.block_on(promoted).is_ok()
    });
    eventually("the seal is lifted", || !is_sealed(&cluster, gives));
    cluster.stop(4);
    let refused = take(&cluster);
    assert!(refused.is_err(), "one that is to stay does not answer");
    assert!(view(&cluster).voters.contains(&gives) && !is_sealed(&cluster, gives));
    cluster.start(4);
    cluster.stop(gives);
    let refused = take(&cluster);
    assert!(refused.is_err(), "it does not answer itself");
    assert!(view(&cluster).voters.contains(&gives));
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

/// What the two admins said of a removal.
#[derive(Clone, Copy)]
struct Word {
    begins: bool,
    holds: bool,
}

#[async_trait::async_trait]
impl Approval for Word {
    async fn begins(&self, _: &Missing) -> bool {
        self.begins
    }
    async fn holds(&self) -> bool {
        self.holds
    }
}

const APPROVED: Word = Word {
    begins: true,
    holds: true,
};

impl Cluster {
    fn missing(&self, gone: u64) -> Missing {
        let leader = &self.up[&self.leader()];
        let beside = self
            .rt
            .block_on(leader.missing_beside(SHARD, gone, &Away::default()));
        beside.unwrap().missing
    }

    fn force_out(&self, gone: u64, shown: &Missing, word: Word) -> Result<(), NotForced> {
        let leader = &self.up[&self.leader()];
        let forced = leader.force_out(SHARD, gone, shown, &word);
        self.rt.block_on(forced)
    }

    fn voters(&self) -> Vec<u64> {
        let view = self.up[&self.leader()].membership_view(SHARD).unwrap();
        view.voters.into_iter().collect()
    }

    /// As if `node`, which runs, had stored a copy of this write.
    fn keeps(&self, node: u64, write: &WriteIntent) {
        let store = self.up[&node].intent_store(SHARD).unwrap();
        store.put(write.clone()).unwrap();
    }

    /// As if `node` had stored a copy just before it stopped, and the leader had
    /// not asked for it any more.
    fn keeps_while_down(&self, node: u64, write: &WriteIntent) {
        let held = FjallIntentStore::open(&self.intents(node)).unwrap();
        held.put(write.clone()).unwrap();
        held.flush().unwrap();
    }
}

/// ADR-047 R3-13: of five voters D is dead, E is away and C has lost its last
/// writes. D is forced out. What B had too stays. What only the three had is
/// lost, and stays lost when E comes back with it.
#[test]
#[ignore = "slow: 5-node Raft with a forced removal, twice 35 s"]
fn a_dead_voter_is_forced_out_and_a_lost_write_stays_lost() {
    let mut cluster = Cluster::new(5);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let leader = cluster.leader();
    let others: Vec<u64> = (1..=5).filter(|n| *n != leader).collect();
    let (dead, away, b, c) = (others[0], others[1], others[2], others[3]);
    let _dead = cluster.silence(dead);
    // The clock of the node that sequenced it was 15 s ahead.
    let lost = intent(now_ms() + 15_000, 3);
    cluster.stop(away);
    cluster.keeps_while_down(away, &lost);
    cluster.stop(c);
    cluster.lose_intents(c);
    cluster.start(c);
    cluster.keeps(b, &intent(now_ms(), 2));

    let shown = Missing {
        unsure: [c].into(),
        silent: [away].into(),
    };
    assert_eq!(cluster.missing(dead), shown);
    let too_little = Missing {
        unsure: [c].into(),
        silent: [].into(),
    };
    let refused = cluster.force_out(dead, &too_little, APPROVED);
    assert!(
        matches!(&refused, Err(NotForced::OthersMissing(now)) if *now == shown),
        "{refused:?}"
    );
    let not_now = Word {
        begins: false,
        ..APPROVED
    };
    let refused = cluster.force_out(dead, &shown, not_now);
    assert!(
        matches!(refused, Err(NotForced::NotApproved)),
        "{refused:?}"
    );
    let fenced = |node| {
        let store = cluster.up[&node].intent_store(SHARD).unwrap();
        store.fenced()
    };
    assert_eq!([leader, b, c].map(fenced), [[0; 0]; 3], "nothing is begun");
    let withdrawn = Word {
        holds: false,
        ..APPROVED
    };
    let refused = cluster.force_out(dead, &shown, withdrawn);
    assert!(
        matches!(refused, Err(NotForced::NotApproved)),
        "{refused:?}"
    );
    assert_eq!(cluster.voters().len(), 5);
    assert_eq!(cluster.decided(leader, &lost), None, "nothing is given up");

    std::thread::scope(|s| {
        let forced = s.spawn(|| cluster.force_out(dead, &shown, APPROVED));
        let mut key = 10;
        while !forced.is_finished() {
            std::thread::sleep(Duration::from_secs(2));
            let written = cluster.write(leader, intent(now_ms(), key));
            assert!(written.is_ok(), "{key}: {written:?}");
            key += 1;
        }
        forced.join().unwrap().unwrap();
    });
    assert!(!cluster.voters().contains(&dead));
    assert_eq!(cluster.voters().len(), 4);
    for node in [leader, b, c] {
        let store = cluster.up[&node].intent_store(SHARD).unwrap();
        assert_eq!(store.fenced(), [dead], "node {node}");
    }

    cluster.start(away);
    eventually("a barrier", || cluster.barrier().is_ok());
    let log = cluster.log(leader);
    assert_eq!(log[..2], [1, 2]);
    assert!(!log.contains(&3), "a lost write came back: {log:?}");
    let written = log.iter().filter(|key| **key >= 10).count();
    assert!(written >= 10, "{log:?}");
    eventually("the returned node has given its copy up", || {
        let store = cluster.up[&away].intent_store(SHARD).unwrap();
        !store
            .pending_seqs()
            .unwrap()
            .contains(&lost.perspective_seq)
    });
}

/// ADR-047 R3-13: a new leader cannot recover, with D dead and C unsure. For the
/// removal it goes on without D, and for nothing else.
#[test]
#[ignore = "slow: 4-node Raft with a forced removal, 35 s"]
fn a_new_leader_that_cannot_recover_forces_a_dead_voter_out() {
    let mut cluster = Cluster::new(4);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let old = cluster.leader();
    let others: Vec<u64> = (1..=4).filter(|n| *n != old).collect();
    let (dead, b, c) = (others[0], others[1], others[2]);
    let _dead = cluster.silence(dead);
    cluster.stop(c);
    cluster.lose_intents(c);
    cluster.stop(old);
    cluster.start(c);
    cluster.start(old);
    eventually("a leader", || cluster.leader() != dead);
    cluster.keeps(b, &intent(now_ms(), 2));

    let shown = Missing {
        unsure: [c].into(),
        silent: [].into(),
    };
    std::thread::scope(|s| {
        let forced = s.spawn(|| cluster.force_out(dead, &shown, APPROVED));
        let mut asked = 0;
        while !forced.is_finished() {
            let given = cluster.barrier();
            // It may have ended while the barrier was asked for.
            assert!(given.is_err() || cluster.voters().len() == 3, "{given:?}");
            asked += 1;
        }
        assert!(asked > 3, "{asked} barriers");
        forced.join().unwrap().unwrap();
    });
    eventually("a barrier", || cluster.barrier().is_ok());
    assert_eq!(cluster.log(cluster.leader()), [1, 2]);
    eventually("C is complete", || cluster.missing(dead).unsure.is_empty());
}

/// The admins' word, while something happens.
#[derive(Default)]
struct Meanwhile {
    asked: AtomicBool,
    done: AtomicBool,
}

#[async_trait::async_trait]
impl Approval for Meanwhile {
    async fn begins(&self, _: &Missing) -> bool {
        self.asked.store(true, Ordering::SeqCst);
        while !self.done.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        true
    }
    async fn holds(&self) -> bool {
        true
    }
}

/// ADR-047 R3-13: B was complete when the removal began, and loses its writes right
/// after. The admins were not told of it, so nothing is given up.
#[test]
#[ignore = "slow: 4-node Raft with a forced removal"]
fn a_voter_that_loses_its_writes_meanwhile_ends_the_removal() {
    b_loses_its_writes(Duration::ZERO);
}

/// As above, but while the removal waits for the clocks: the last round sees it.
#[test]
#[ignore = "slow: 4-node Raft with a forced removal, 35 s"]
fn a_voter_that_loses_its_writes_late_ends_the_removal() {
    b_loses_its_writes(Duration::from_secs(10));
}

/// B loses its writes so long `after` the removal has begun; if at once, before the
/// fences. Who leads can change on a busy machine, which ends the removal, too: then from
/// the beginning.
fn b_loses_its_writes(after: Duration) {
    let stayed = (1..=5).any(|_| b_loses_its_writes_under_one_leader(after));
    assert!(stayed, "five times another leader came");
}

/// Whether the leader stayed. If not, nothing is shown.
fn b_loses_its_writes_under_one_leader(after: Duration) -> bool {
    let mut cluster = Cluster::new(4);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let leader = cluster.leader();
    let others: Vec<u64> = (1..=4).filter(|n| *n != leader).collect();
    let (dead, b, c) = (others[0], others[1], others[2]);
    let _dead = cluster.silence(dead);
    cluster.stop(c);
    cluster.lose_intents(c);
    cluster.start(c);
    let shown = Missing {
        unsure: [c].into(),
        silent: [].into(),
    };
    assert_eq!(cluster.missing(dead), shown);

    let (store, rt) = (
        cluster.up.remove(&leader).unwrap(),
        cluster.rt.handle().clone(),
    );
    let word = Meanwhile::default();
    let now = Missing {
        unsure: [b, c].into(),
        silent: [].into(),
    };
    let leads = || store.membership_view(SHARD).unwrap().leader == Some(leader);
    let stayed = std::thread::scope(|s| {
        let forced = s.spawn(|| rt.block_on(store.force_out(SHARD, dead, &shown, &word)));
        eventually("the removal begins or is refused", || {
            word.asked.load(Ordering::SeqCst) || forced.is_finished()
        });
        if !after.is_zero() {
            word.done.store(true, Ordering::SeqCst);
            std::thread::sleep(after);
        }
        let lost = NotForced::Log(LogError::LeaderUnavailable(SHARD)).to_string();
        if forced.is_finished() {
            let forced = forced.join().unwrap().unwrap_err();
            assert_eq!(forced.to_string(), lost);
            return false;
        }
        cluster.stop(b);
        cluster.lose_intents(b);
        cluster.start(b);
        eventually("B is back", || {
            let beside = rt.block_on(store.missing_beside(SHARD, dead, &Away::default()));
            !leads() || beside.is_ok_and(|beside| beside.missing == now)
        });
        word.done.store(true, Ordering::SeqCst);
        let forced = forced.join().unwrap();
        if !leads() || forced.as_ref().is_err_and(|e| e.to_string() == lost) {
            assert!(forced.is_err());
            return false;
        }
        assert!(
            matches!(&forced, Err(NotForced::OthersMissing(missing)) if *missing == now),
            "{forced:?}"
        );
        true
    });
    if !stayed {
        eprintln!("another leader came: from the beginning");
        return false;
    }
    cluster.up.insert(leader, store);
    assert_eq!(cluster.voters(), [1, 2, 3, 4]);
    true
}

/// ADR-047 R3-13: D was cut off, not dead, and comes back while it is being forced
/// out. Then nothing is given up: it leaves without a loss. Another leader ends the removal,
/// too: then from the beginning.
#[test]
#[ignore = "slow: 4-node Raft with a forced removal, 35 s"]
fn a_voter_that_comes_back_in_time_is_not_forced_out() {
    let stayed = (1..=5).any(|_| a_voter_comes_back_under_one_leader());
    assert!(stayed, "five times another leader came");
}

/// Whether the leader stayed. If not, nothing is shown.
fn a_voter_comes_back_under_one_leader() -> bool {
    let mut cluster = Cluster::new(4);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let leader = cluster.leader();
    let others: Vec<u64> = (1..=4).filter(|n| *n != leader).collect();
    let (back, c) = (others[0], others[1]);
    cluster.stop(back);
    cluster.keeps_while_down(back, &intent(now_ms(), 2));
    cluster.stop(c);
    cluster.lose_intents(c);
    cluster.start(c);

    let shown = Missing {
        unsure: [c].into(),
        silent: [].into(),
    };
    assert_eq!(cluster.missing(back), shown);
    let (store, rt) = (
        cluster.up.remove(&leader).unwrap(),
        cluster.rt.handle().clone(),
    );
    let lost = NotForced::Log(LogError::LeaderUnavailable(SHARD)).to_string();
    let stayed = std::thread::scope(|s| {
        let forced = s.spawn(|| rt.block_on(store.force_out(SHARD, back, &shown, &APPROVED)));
        std::thread::sleep(Duration::from_secs(25));
        let too_early = forced.is_finished();
        cluster.start(back);
        let forced = forced.join().unwrap().unwrap_err();
        if forced.to_string() == lost {
            eprintln!("another leader came: from the beginning");
            return false;
        }
        assert!(!too_early, "{forced:?}");
        assert!(matches!(forced, NotForced::Answers), "{forced:?}");
        true
    });
    if !stayed {
        return false;
    }
    cluster.up.insert(leader, store);
    assert_eq!(cluster.voters(), [1, 2, 3, 4]);
    eventually("the removal without a loss", || {
        let leader = &cluster.up[&cluster.leader()];
        let removal = leader.seal_and_remove_member(SHARD, back);
        cluster.rt.block_on(removal).is_ok()
    });
    assert_eq!(cluster.log(cluster.leader()), [1, 2]);
    true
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

/// The same when a voter was to lose its vote. Who finishes that does not know whether it was to
/// leave, and so it stays as a learner (ADR-030, "votes leave slow disks").
#[test]
#[ignore = "slow: 3-node Raft with a restart"]
fn a_half_made_removal_leaves_a_learner() {
    let mut cluster = Cluster::new(3);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let leader = cluster.leader();
    let mut others = (1..=3).filter(|node| *node != leader);
    let (away, goes) = (others.next().unwrap(), others.next().unwrap());
    cluster.stop(away);
    let remove = cluster.up[&leader].seal_and_remove_member(SHARD, goes);
    let within = Duration::from_secs(8);
    let removed = cluster
        .rt
        .block_on(async { tokio::time::timeout(within, remove).await });
    assert!(
        !matches!(removed, Ok(Ok(()))),
        "it needs the voter that is away"
    );
    cluster.start(away);
    eventually("the change is finished", || {
        (1..=3).any(|node| {
            let finished = cluster.up[&node].finish_change(SHARD);
            matches!(cluster.rt.block_on(finished), Ok(true))
        })
    });
    let view = cluster.up[&cluster.leader()]
        .membership_view(SHARD)
        .unwrap();
    assert!(view.learners.contains(&goes), "{view:?}");
    assert!(!view.voters.contains(&goes), "{view:?}");
}

/// A drain removes no voter while one that stays is sealed: it has just got its vote back.
#[test]
#[ignore = "slow: 4-node Raft"]
fn a_drain_waits_for_the_seal_of_who_stays() {
    let cluster = Cluster::new(4);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let leader = cluster.leader();
    let others: Vec<u64> = (1..=4).filter(|n| *n != leader).collect();
    let (stays, goes) = (others[0], others[1]);
    let store = cluster.up[&stays].intent_store(SHARD).unwrap();
    let seal = || {
        cluster
            .rt
            .block_on(store.seal_and_view(Some(FenceStamp::default())))
    };
    let remove = || {
        let removal = cluster.up[&leader].seal_and_remove_member(SHARD, goes);
        cluster.rt.block_on(removal)
    };
    seal().unwrap();
    assert!(remove().is_err(), "the leader lifts the seal first");
    eventually("it is removed", || remove().is_ok());
    assert!(!cluster.rt.block_on(store.view(None)).unwrap().sealed);
}

/// A seal is lifted soon, and then the dead voter leaves without a loss. So nothing is forced.
#[test]
#[ignore = "slow: 4-node Raft"]
fn nothing_is_forced_because_of_a_seal() {
    let mut cluster = Cluster::new(4);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let leader = cluster.leader();
    let others: Vec<u64> = (1..=4).filter(|n| *n != leader).collect();
    let (dead, sealed) = (others[0], others[1]);
    let _dead = cluster.silence(dead);
    let store = cluster.up[&sealed].intent_store(SHARD).unwrap();
    cluster.rt.block_on(store.seal_and_view(None)).unwrap();
    // The admins would let it lose what the sealed one has.
    let shown = Missing {
        unsure: [sealed].into(),
        silent: [].into(),
    };
    let refused = cluster.force_out(dead, &shown, APPROVED).unwrap_err();
    assert!(refused.to_string().contains("sealed"), "{refused}");
    let fenced = |node| {
        let store = cluster.up[&node].intent_store(SHARD).unwrap();
        store.fenced()
    };
    assert_eq!(
        [leader, others[2]].map(fenced),
        [[0; 0]; 2],
        "nothing is begun"
    );
}

/// Nobody lifts the seal of an older version, which has no stamp. A drain goes on all the same.
#[test]
#[ignore = "slow: 4-node Raft, waits for 30 s"]
fn a_drain_does_not_wait_for_ever_for_a_seal() {
    let cluster = Cluster::new(4);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let leader = cluster.leader();
    let others: Vec<u64> = (1..=4).filter(|n| *n != leader).collect();
    let (stays, goes) = (others[0], others[1]);
    let store = cluster.up[&stays].intent_store(SHARD).unwrap();
    cluster.rt.block_on(store.seal_and_view(None)).unwrap();
    let remove = || {
        let removal = cluster.up[&leader].seal_and_remove_member(SHARD, goes);
        cluster.rt.block_on(removal)
    };
    let waits = remove().unwrap_err();
    assert!(matches!(waits, LogError::ShardBusy { .. }), "{waits}");
    eventually("it is removed", || remove().is_ok());
    assert!(cluster.rt.block_on(store.view(None)).unwrap().sealed);
    eventually("the other two take a write", || {
        cluster.write(leader, intent(now_ms(), 2)).is_ok()
    });
}

/// I-N2: the voter that the leader names leads next, and not the one whose election timer
/// ends first. A write by the old leader goes on to it.
#[test]
#[ignore = "slow: 3-node Raft"]
fn the_voter_that_is_named_leads_next() {
    let cluster = Cluster::new(3);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    for turn in 0..6u8 {
        let from = cluster.leader();
        // Forwards three times, then backwards.
        let to = if turn < 3 {
            from % 3 + 1
        } else {
            (from + 1) % 3 + 1
        };
        // One that is behind would stand in vain.
        eventually("it has the whole log", || {
            let view = cluster.up[&from].membership_view(SHARD).unwrap();
            view.matched.get(&to) >= Some(&view.committed)
        });
        let give = cluster.up[&from].transfer_leader(SHARD, to);
        cluster.rt.block_on(give).unwrap();
        let mut next = from;
        eventually("another leader", || {
            next = cluster.leader();
            next != from
        });
        assert_eq!(next, to, "turn {turn}, from {from}");
        eventually("the old leader takes a write", || {
            cluster.write(from, intent(now_ms(), 2 + turn)).is_ok()
        });
    }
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
        store.settled_ms() >= sent_ms + 10_000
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

/// `I-NG10`, ADR-042 §9.1: a lease is the shard's and not a node's. It is asked for at any node,
/// a new leader has it with its token, and it ends although nobody gives it back.
#[test]
#[ignore = "slow: 3-node Raft with a change of leader"]
fn a_lease_outlives_its_leader_and_ends() {
    let mut cluster = Cluster::new(3);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let asked = |id: u128, who: u8| AskedLease {
        id: uuid::Uuid::from_u128(id),
        file: LeasedFile::new(
            kiseki_common::ids::NamespaceId(uuid::Uuid::from_u128(1)),
            uuid::Uuid::from_u128(5),
        ),
        holder: Holder {
            tenant: TENANT,
            who: [who; 32],
        },
    };
    let change = |cluster: &Cluster, node: u64, change: LeaseChange| {
        cluster.lease_call(node, LeaseCall::Change(change)).ok()
    };
    let held = |said| matches!(said, Some(LeaseSaid::Is(LeaseAnswer::Held { .. })));
    let token = |said| match said {
        Some(LeaseSaid::Is(LeaseAnswer::Holds { token, .. })) => Some(token),
        _ => None,
    };
    let (one, two) = (asked(1, 1), asked(2, 2));
    for node in 1..=3 {
        eventually("the same lease from each node", || {
            token(change(&cluster, node, LeaseChange::Take(one, 20_000))) == Some(1)
        });
        assert!(held(change(&cluster, node, LeaseChange::Take(two, 20_000))));
    }

    let leader = cluster.leader();
    cluster.stop(leader);
    let began = Instant::now();
    let node = (1..=3).find(|n| *n != leader).unwrap();
    eventually("a new leader that knows the lease", || {
        held(change(&cluster, node, LeaseChange::Take(two, 20_000)))
    });
    let good = |token| {
        let (file, id) = (one.file, one.id);
        LeaseCall::Look(vec![LeaseProof { file, id, token }])
    };
    let looked = cluster.lease_call(node, good(1)).unwrap();
    assert_eq!(looked, LeaseSaid::Good);
    eventually("the end of the lease", || {
        token(change(&cluster, node, LeaseChange::Take(two, 20_000))) == Some(2)
    });
    assert!(began.elapsed() > Duration::from_secs(5), "too early");
    let looked = cluster.lease_call(node, good(1)).unwrap();
    assert_eq!(looked, LeaseSaid::Fenced { current: 2 });
}

/// ADR-003 Rev 3, step 5: each member lets go of what is under a retired key, a follower and one
/// that comes back too, and what waits for the log at a member counts.
#[test]
#[ignore = "slow: 3-node Raft with restarts"]
fn every_member_lets_go_of_what_is_under_a_retired_key() {
    let mut cluster = Cluster::new(3);
    eventually("a first write", || {
        cluster.write(1, intent(now_ms(), 1)).is_ok()
    });
    let still = |cluster: &Cluster, node: u64| {
        let asked = cluster.up[&node].let_go(SHARD, 1, true);
        cluster.rt.block_on(asked).unwrap()
    };
    let consumed = |cluster: &Cluster| {
        for store in cluster.up.values() {
            let tip = cluster.rt.block_on(store.shard_health(SHARD)).unwrap().tip;
            store.report_consumer_position(SHARD, HYDRATOR_CONSUMER, tip);
        }
    };

    eventually("it is in every log", || {
        (1..=3).all(|node| still(&cluster, node).in_state > 0)
    });

    // One is away and has not consumed it: nobody may let go.
    let away = (1..=3).find(|node| *node != cluster.leader()).unwrap();
    cluster.stop(away);
    let until = Instant::now() + Duration::from_secs(12);
    while Instant::now() < until {
        consumed(&cluster);
        for node in cluster.up.keys() {
            let left = still(&cluster, *node);
            assert!(left.in_state > 0, "node {node}: {left:?}");
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    cluster.start(away);
    let all_through = |cluster: &Cluster| {
        eventually("no member has anything old", || {
            consumed(cluster);
            let left = cluster.up.keys().map(|node| still(cluster, *node));
            left.filter(|left| !left.is_nothing()).count() == 0
        });
    };
    all_through(&cluster);

    // What a restart reads is not old either.
    for node in 1..=3 {
        cluster.stop(node);
        cluster.start(node);
    }
    eventually("the log answers", || cluster.barrier().is_ok());
    all_through(&cluster);

    // A write that only one node has, and that no majority can put into the log.
    (1..=3).for_each(|node| cluster.stop(node));
    let held = FjallIntentStore::open(&cluster.intents(1)).unwrap();
    held.put(intent(now_ms(), 2)).unwrap();
    held.flush().unwrap();
    drop(held);
    cluster.start(1);
    assert_eq!(still(&cluster, 1).waiting, 1);
}
