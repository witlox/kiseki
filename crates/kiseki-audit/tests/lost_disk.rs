#![allow(clippy::unwrap_used)]
//! A member of the audit group loses its disk. The control plane is looked
//! after by the same code (`kiseki_raft::Tended`).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_audit::event::{AuditEvent, AuditEventType};
use kiseki_audit::raft::openraft_store::AUDIT_RAFT_GROUP_ID;
use kiseki_audit::raft::{AuditTypeConfig, OpenRaftAuditStore, StoredMembership};
use kiseki_common::ids::{NodeId, SequenceNumber};
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_raft::tcp_transport::{rpc_call, RaftRpcListener};
use kiseki_raft::{DiskId, KisekiNode};
use openraft::raft::{AppendEntriesResponse, VoteResponse};

fn event() -> AuditEvent {
    let hlc = HybridLogicalClock {
        physical_ms: 1000,
        logical: 0,
        node_id: NodeId(1),
    };
    let wall = WallTime {
        millis_since_epoch: 1000,
        timezone: "UTC".into(),
    };
    AuditEvent {
        sequence: SequenceNumber(0),
        timestamp: DeltaTimestamp {
            hlc,
            wall,
            quality: ClockQuality::Ntp,
        },
        event_type: AuditEventType::AdminAction,
        tenant_id: None,
        actor: "a".into(),
        description: "b".into(),
        origin_node: None,
    }
}

/// A node with a runtime of its own, so that it can lose power.
struct Node {
    rt: tokio::runtime::Runtime,
    store: Arc<OpenRaftAuditStore>,
}

impl Node {
    fn start(id: u64, peers: &BTreeMap<u64, String>, dir: &Path) -> Self {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let listener = RaftRpcListener::new(peers[&id].clone(), None);
        let registry = listener.registry();
        registry.keep_on(DiskId::of(dir).unwrap());
        rt.spawn(listener.run());
        let deadline = Instant::now() + Duration::from_secs(20);
        // The one before it may still be releasing its files.
        let store = loop {
            let opened = OpenRaftAuditStore::open(id, peers, Some(dir), Some(&registry));
            match rt.block_on(opened) {
                Ok(store) => break Arc::new(store),
                Err(e) => assert!(Instant::now() < deadline, "node {id}: {e}"),
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        Self { rt, store }
    }

    fn stop(self) {
        drop(self.store);
        self.rt.shutdown_timeout(Duration::from_secs(5));
    }

    fn append(&self) -> bool {
        self.rt.block_on(self.store.append(event())).is_ok()
    }

    fn voters(&self) -> Vec<u64> {
        self.store.voters().into_iter().map(|(id, _)| id).collect()
    }
}

fn eventually(what: &str, mut holds: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !holds() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whatever a request is, it is refused if it is for a member with another
/// disk. Which disk a node has, and whether it has the group, it says to all.
#[test]
fn a_node_answers_for_its_own_disk_only() {
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = free.local_addr().unwrap().to_string();
    drop(free);
    let [dir, other] = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let node = Node::start(1, &[(1, addr.clone())].into(), dir.path());
    eventually("it leads", || node.append());

    let group = AUDIT_RAFT_GROUP_ID;
    let mine = DiskId::of(dir.path()).unwrap();
    let other = DiskId::of(other.path()).unwrap();
    let says = node.rt.block_on(kiseki_raft::standing(&addr, group, None));
    let has = kiseki_raft::Standing {
        disk: Some(mine),
        has_group: true,
    };
    assert_eq!(says.unwrap(), has);
    for tag in ["append_entries", "vote", "full_snapshot"] {
        // No more than the disk: nothing else is read if it is another one.
        let ask = |disk: Option<DiskId>| {
            let asked = rpc_call::<_, ()>(&addr, group, tag, None, &disk);
            node.rt.block_on(asked).unwrap_err().to_string()
        };
        for disk in [Some(other), None] {
            assert!(ask(disk).contains("another disk"), "{tag}: {}", ask(disk));
        }
        assert!(!ask(Some(mine)).contains("another disk"), "{tag}");
    }
}

/// A node that has voted and has no log of the group does not keep the member
/// that begins it from doing so: nothing can have been committed.
#[test]
fn a_saved_vote_is_no_group() {
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = free.local_addr().unwrap().to_string();
    drop(free);
    let nowhere = "127.0.0.1:1".to_owned();
    let peers = [(1, nowhere.clone()), (2, addr.clone()), (3, nowhere)].into();
    let dir = tempfile::tempdir().unwrap();
    let node = Node::start(2, &peers, dir.path());
    let ask = openraft::raft::VoteRequest::<AuditTypeConfig> {
        vote: openraft::Vote::new(1, 1),
        last_log_id: None,
    };
    let ask = (Some(DiskId::of(dir.path()).unwrap()), ask);
    let asked = rpc_call(&addr, AUDIT_RAFT_GROUP_ID, "vote", None, &ask);
    let answer: VoteResponse<AuditTypeConfig> = node.rt.block_on(asked).unwrap();
    assert!(answer.vote_granted);
    let says = kiseki_raft::standing(&addr, AUDIT_RAFT_GROUP_ID, None);
    assert!(!node.rt.block_on(says).unwrap().has_group);
}

/// A member that is taken in again gets the group's log from its start, and
/// with it the membership from before its loss, in which it is a voter. A
/// majority of those voters may lack what was acknowledged since. So it stands
/// for election only once the membership names the disk that it has.
#[test]
#[ignore = "slow: waits for elections that must not come"]
fn a_member_stands_for_election_on_its_own_disk_only() {
    use openraft::raft::AppendEntriesRequest;
    use openraft::testing::log_id;
    type Append = AppendEntriesRequest<AuditTypeConfig>;

    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = free.local_addr().unwrap().to_string();
    drop(free);
    // Nobody but a candidate calls the other voters.
    let others = [(); 2].map(|()| std::net::TcpListener::bind("127.0.0.1:0").unwrap());
    let called = |within: u64| {
        let deadline = Instant::now() + Duration::from_secs(within);
        while Instant::now() < deadline {
            for other in &others {
                other.set_nonblocking(true).unwrap();
                if other.accept().is_ok() {
                    return true;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    };
    let mut peers: BTreeMap<u64, String> = (1..)
        .zip(others.iter().map(|l| l.local_addr().unwrap().to_string()))
        .collect();
    peers.insert(3, addr.clone());

    let [dir, before] = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let mine = DiskId::of(dir.path()).unwrap();
    let before = DiskId::of(before.path()).unwrap();
    let mut node = Node::start(3, &peers, dir.path());
    // The leader, node 2, sends the entry at `index`: a membership that names
    // this node on `disk`.
    let send = |node: &Node, index: u64, disk: DiskId| {
        let nodes = peers.iter().map(|(id, addr)| {
            let disk = (*id == 3).then_some(disk);
            (*id, KisekiNode::new(addr).on_disk(disk))
        });
        let nodes: BTreeMap<u64, KisekiNode> = nodes.collect();
        let voters = vec![nodes.keys().copied().collect()];
        let members = openraft::Membership::new(voters, nodes).unwrap();
        let at = |index| log_id::<AuditTypeConfig>(1, 2, index);
        let entry = openraft::entry::RaftEntry::new_membership(at(index), members);
        let rpc = Append {
            vote: openraft::Vote::new_committed(1, 2),
            prev_log_id: index.checked_sub(1).map(at),
            entries: vec![entry],
            leader_commit: Some(at(index)),
        };
        let group = AUDIT_RAFT_GROUP_ID;
        let rpc = (Some(mine), rpc);
        let sent = rpc_call(&addr, group, "append_entries", None, &rpc);
        let answer: AppendEntriesResponse<AuditTypeConfig> = node.rt.block_on(sent).unwrap();
        assert!(answer.is_success(), "{answer:?}");
    };

    send(&node, 0, before);
    assert!(!called(8), "a candidate on a disk that it lost");
    node.stop();
    node = Node::start(3, &peers, dir.path());
    assert!(!called(8), "the same after a restart");
    send(&node, 1, mine);
    assert!(called(20), "it is a voter on this disk");
    node.stop();
    node = Node::start(3, &peers, dir.path());
    assert!(called(20), "the same after a restart");
    node.stop();
}

/// A node that was evicted (ADR-035) keeps its vote until it ends: only a voter may hand over
/// records. Then its seat is gone: of four members two can be down, if one of them was evicted.
/// One that was cut off meanwhile hears of it, as a learner, and never votes again.
#[test]
#[ignore = "slow: 4-node Raft with members that end"]
fn a_member_that_left_the_cluster_loses_its_seat() {
    let free: Vec<_> = (0..4)
        .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    let addrs = free.iter().map(|l| l.local_addr().unwrap().to_string());
    let peers: BTreeMap<u64, String> = (1..).zip(addrs).collect();
    drop(free);
    let dirs: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let start = |id: u64| {
        let node = Node::start(id, &peers, dirs[usize::try_from(id).unwrap() - 1].path());
        (id, node)
    };
    let mut up: BTreeMap<u64, Node> = (1..=4).map(start).collect();
    eventually("a record", || up.values().any(Node::append));
    let note = |up: &BTreeMap<u64, Node>| {
        for node in up.values() {
            node.store.left().note([4].into());
        }
    };
    note(&up);
    std::thread::sleep(Duration::from_secs(5));
    assert!(up.values().all(|n| n.voters() == [1, 2, 3, 4]), "it is up");

    up.remove(&4).unwrap().stop();
    eventually("its seat is gone", || {
        up.values().all(|n| n.voters() == [1, 2, 3])
    });
    let had = up[&1].store.total_events();
    up.extend([start(4)]);
    eventually("it has what was decided", || {
        up[&4].voters() == [1, 2, 3] && up[&4].store.total_events() >= had
    });
    std::thread::sleep(Duration::from_secs(5));
    assert!(
        up.values().all(|n| n.voters() == [1, 2, 3]),
        "no vote again"
    );

    up.remove(&4).unwrap().stop();
    up.remove(&3).unwrap().stop();
    eventually("a record of two", || up.values().any(Node::append));
    // A restart with the list of nodes as it was, and with the shorter one.
    let shorter: BTreeMap<u64, String> = peers.clone().into_iter().filter(|n| n.0 != 4).collect();
    for list in [&peers, &shorter] {
        up.remove(&2).unwrap().stop();
        up.insert(2, Node::start(2, list, dirs[1].path()));
        let stored = up[&2].store.stored_membership(Duration::from_secs(10));
        let stored = up[&2].rt.block_on(stored);
        assert_eq!(stored, StoredMembership::Voters(list.clone()));
    }
}

/// I-A1: the lowest member, which began the group, comes back with an empty
/// disk. It must not begin the group again, nor vote for a member that lacks a
/// record. It is taken in again, and then counts as a voter.
#[test]
#[ignore = "slow: 3-node Raft with restarts"]
fn a_member_that_lost_its_disk_is_taken_in_again() {
    let free: Vec<_> = (0..3)
        .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    let addrs = free.iter().map(|l| l.local_addr().unwrap().to_string());
    let peers: BTreeMap<u64, String> = (1..).zip(addrs).collect();
    drop(free);
    let mut dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let mut up: BTreeMap<u64, Node> = BTreeMap::new();
    for (id, dir) in (1..).zip(&dirs) {
        up.insert(id, Node::start(id, &peers, dir.path()));
    }
    eventually("a record", || up.values().any(Node::append));
    eventually("all have it", || {
        up.values().all(|n| n.store.total_events() == 1)
    });

    // Node 2 lacks the second record.
    up.remove(&2).unwrap().stop();
    eventually("a second record", || up.values().any(Node::append));
    eventually("1 and 3 have it", || {
        up.values().all(|n| n.store.total_events() == 2)
    });
    up.remove(&3).unwrap().stop();
    up.remove(&1).unwrap().stop();
    dirs[0] = tempfile::tempdir().unwrap();
    for id in [1_u64, 2] {
        let dir = &dirs[usize::try_from(id).unwrap() - 1];
        up.insert(id, Node::start(id, &peers, dir.path()));
    }
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(100));
        assert!(!up.values().any(Node::append), "two that lack a record");
    }

    up.insert(3, Node::start(3, &peers, dirs[2].path()));
    // While node 1 is out, another member restarts. It must not take the group
    // for one with another configuration, and stay away (production does).
    eventually("node 1 is out", || up[&3].voters() == [2, 3]);
    up.remove(&1).unwrap().stop();
    up.remove(&2).unwrap().stop();
    up.insert(2, Node::start(2, &peers, dirs[1].path()));
    let within = Duration::from_secs(10);
    let stored = up[&2].store.stored_membership(within);
    let stored = up[&2].rt.block_on(stored);
    assert_eq!(stored, StoredMembership::Voters(peers.clone()));
    up.insert(1, Node::start(1, &peers, dirs[0].path()));
    eventually("node 1 is a voter again", || {
        up[&1].voters() == [1, 2, 3] && up[&1].store.total_events() == 2
    });
    up.remove(&2).unwrap().stop();
    eventually("a record that needs node 1", || {
        up.values().any(Node::append)
    });
    eventually("it has that record", || up[&1].store.total_events() == 3);
}
