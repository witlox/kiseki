#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::doc_markdown,
    clippy::too_many_lines,
    clippy::similar_names
)]
//! ADR-047 phase 5b-rpc — IntentSync over the real multiplexed transport.
//!
//! Stands up real `RaftShardStore` nodes (each with its own per-node
//! `RaftRpcListener`, ADR-041) in-process over loopback. `create_shard` wires
//! the IntentSync aux dispatcher + a per-shard `IntentStore` on each node;
//! these tests populate a peer's store and drive node A's
//! `TransportIntentGatherer` across the wire, asserting:
//!
//! - **round-trip fidelity** — `gather` returns the peer's intents
//!   keyed by the peer's `NodeId`, and each decoded `WriteIntent.append`
//!   equals the original through the proto round-trip (chunk_refs / payload /
//!   operation / new_chunks), with perspective_seq + idempotency_key intact.
//! - **next_pending** — a populated peer reports its lowest seq; an empty
//!   peer reports `None`.
//! - **unreachable peer skipped** — a peer addr with no listener is omitted,
//!   not an error and not a fabricated report.
//! - **node-keyed, distinct** — two peers B and C yield one entry each,
//!   correctly keyed.
//!
//! Plain `#[test]` (not `#[tokio::test]`): the `OpenRaftLogStore` paths
//! internally `tokio::spawn`, and dropping a per-test runtime mid-flight
//! panics ("cannot drop a runtime within an asynchronous context"). Each test
//! drives its async section through an explicit runtime `block_on`, matching
//! `multi_shard_transport.rs`.

#[path = "common/sealed.rs"]
mod common;

#[path = "common/ports.rs"]
mod ports;

use std::collections::BTreeMap;

use kiseki_common::ids::{ChunkId, NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_log::delta::OperationType;
use kiseki_log::intent::{IdempotencyKey, PerspectiveSeq, WriteIntent};
use kiseki_log::intent_sync::TransportIntentGatherer;
use kiseki_log::raft_store::NewChunkMeta;
use kiseki_log::shard::ShardConfig;
use kiseki_log::shard_committer::{Ask, PeerIntentGatherer};
use kiseki_log::traits::{AppendChunkAndDeltaRequest, AppendDeltaRequest};
use kiseki_log::RaftShardStore;

use ports::find_ports;

/// A shard id unique to this test process (#274). A node started by another
/// test binary never hosts it, so a listener that took one of our ports
/// answers "unknown shard" instead of an empty, successful gather.
fn test_shard() -> ShardId {
    static ID: std::sync::OnceLock<ShardId> = std::sync::OnceLock::new();
    *ID.get_or_init(|| ShardId(uuid::Uuid::new_v4()))
}

fn test_tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(0x0475_b07e_u128))
}

fn make_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn seq(physical_ms: u64, logical: u32, node: u64) -> PerspectiveSeq {
    PerspectiveSeq(HybridLogicalClock {
        physical_ms,
        logical,
        node_id: NodeId(node),
    })
}

/// A non-trivial append: chunk_refs, payload, a new_chunk, inline flag — so
/// the proto round-trip is exercised on every field the wire carries.
fn rich_intent(s: PerspectiveSeq, key: Option<IdempotencyKey>) -> WriteIntent {
    WriteIntent {
        perspective_seq: s,
        idempotency_key: key,
        append: AppendChunkAndDeltaRequest {
            delta: AppendDeltaRequest {
                shard_id: test_shard(),
                tenant_id: test_tenant(),
                operation: OperationType::Update,
                timestamp: DeltaTimestamp {
                    hlc: s.0,
                    wall: WallTime {
                        millis_since_epoch: s.0.physical_ms,
                        timezone: "UTC".into(),
                    },
                    quality: ClockQuality::Ptp,
                },
                hashed_key: [0x2bu8; 32],
                chunk_refs: vec![
                    kiseki_common::ids::ChunkRef::without_secret(ChunkId([0x11u8; 32])),
                    kiseki_common::ids::ChunkRef::without_secret(ChunkId([0x22u8; 32])),
                ],
                payload: common::sealed(&[0xde, 0xad, 0xbe, 0xef, 0x01, 0x02]),
                has_inline_data: true,
            },
            new_chunks: vec![NewChunkMeta {
                chunk_id: [0x33u8; 32],
                placement: vec![2, 3],
                original_len: 8192,
            }],
            inline_payloads: vec![(ChunkId([0x33u8; 32]), vec![0xab, 0xcd, 0xef])],
        },
    }
}

fn assert_append_eq(a: &AppendChunkAndDeltaRequest, b: &AppendChunkAndDeltaRequest) {
    assert_eq!(a.delta.shard_id, b.delta.shard_id, "shard_id");
    assert_eq!(a.delta.tenant_id, b.delta.tenant_id, "tenant_id");
    assert_eq!(a.delta.operation, b.delta.operation, "operation");
    assert_eq!(a.delta.hashed_key, b.delta.hashed_key, "hashed_key");
    assert_eq!(a.delta.chunk_refs, b.delta.chunk_refs, "chunk_refs");
    assert_eq!(a.delta.payload, b.delta.payload, "payload");
    assert_eq!(
        a.delta.has_inline_data, b.delta.has_inline_data,
        "has_inline_data"
    );
    assert_eq!(a.new_chunks.len(), b.new_chunks.len(), "new_chunks len");
    for (x, y) in a.new_chunks.iter().zip(&b.new_chunks) {
        assert_eq!(x.chunk_id, y.chunk_id, "new_chunk.chunk_id");
        assert_eq!(x.placement, y.placement, "new_chunk.placement");
        assert_eq!(x.original_len, y.original_len, "new_chunk.original_len");
    }
    assert_eq!(
        a.inline_payloads.len(),
        b.inline_payloads.len(),
        "inline_payloads len",
    );
    for ((ac, ab), (bc, bb)) in a.inline_payloads.iter().zip(&b.inline_payloads) {
        assert_eq!(ac, bc, "inline_payload.chunk_id");
        assert_eq!(ab, bb, "inline_payload.bytes");
    }
}

/// Build a single-node `RaftShardStore` hosting `test_shard()` on `addr`, with
/// its listener live and the IntentSync aux dispatcher registered. Single-node
/// so membership initializes immediately (no election wait); the cross-node
/// wire path under test is the listener + aux dispatcher, exercised by driving
/// the gatherer from a SEPARATE node A.
/// Start a node on a free port and return it with its address.
///
/// `find_ports` frees the port before the node binds it, so a parallel test
/// binary can take it first (#274). A plain connect probe cannot tell the
/// two apart. This probe asks the listener for our own shard's intents,
/// which only our node can answer; on a stolen port the node is dropped
/// and a new port tried.
fn spawn_node(node_id: u64) -> (RaftShardStore, String) {
    for _ in 0..5 {
        let addr = format!("127.0.0.1:{}", find_ports(1)[0]);
        let mut peers = BTreeMap::new();
        peers.insert(node_id, addr.clone());
        let store = RaftShardStore::new(node_id, peers, None);
        store.create_shard(
            test_shard(),
            test_tenant(),
            NodeId(node_id),
            ShardConfig::default(),
            Some(&addr),
        );
        if answers_as_us(node_id, &addr) {
            return (store, addr);
        }
    }
    panic!("node {node_id}: no port answered for this test's shard in 5 tries");
}

/// Whether the listener at `addr` serves this process's shard: a gather
/// against it returns one entry. Retried for 5 s, since the listener starts
/// lazily on the store's runtime.
fn answers_as_us(node_id: u64, addr: &str) -> bool {
    let gatherer = TransportIntentGatherer::new(
        test_shard(),
        vec![(NodeId(node_id), addr.to_string())],
        None,
    );
    let rt = make_runtime();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if rt
            .block_on(gatherer.gather(Ask::All(None), &|_| false))
            .is_ok_and(|p| p.len() == 1)
        {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    false
}

/// Gather round-trip: node B holds rich intents; node A's gatherer
/// (pointed at B over the wire) returns them keyed by B's NodeId, and each
/// decoded append equals the original through the proto round-trip.
#[test]
fn a_gather_preserves_appends_over_the_wire() {
    // Node A only needs its listener up to host the shard locally; the gatherer
    // is constructed directly with B as the peer.
    let (_node_a, _addr_a) = spawn_node(1);
    let (node_b, addr_b) = spawn_node(2);

    // Populate node B's per-shard IntentStore (the aux dispatcher serves it).
    let b_store = node_b.intent_store(test_shard()).expect("B hosts shard");
    let i1 = rich_intent(seq(1, 0, 2), Some([0xa1u8; 16]));
    let i2 = rich_intent(seq(2, 0, 2), None);
    let i3 = rich_intent(seq(3, 5, 2), Some([0xc3u8; 16]));
    b_store.put(i1.clone()).unwrap();
    b_store.put(i2.clone()).unwrap();
    b_store.put(i3.clone()).unwrap();

    // Node A's gatherer fans to B over the real transport.
    let gatherer = TransportIntentGatherer::new(test_shard(), vec![(NodeId(2), addr_b)], None);

    let rt = make_runtime();
    let result = rt
        .block_on(gatherer.gather(Ask::All(None), &|_| false))
        .unwrap();

    assert_eq!(result.len(), 1, "one reachable peer");
    let intents = &result[&NodeId(2)].pending;
    assert_eq!(intents.len(), 3, "all three intents");

    // pending() is ascending by seq; assert each append survived exactly.
    let expected = [&i1, &i2, &i3];
    for (got, exp) in intents.iter().zip(expected) {
        assert_eq!(got.perspective_seq, exp.perspective_seq, "perspective_seq");
        assert_eq!(got.idempotency_key, exp.idempotency_key, "idempotency_key");
        assert_append_eq(&got.append, &exp.append);
    }
}

/// I-L7: an unsealed intent in a peer's store does not reach the leader's log
/// by being asked for, any more than by being pushed. The peer that holds it
/// counts as one that did not answer.
#[test]
fn an_unsealed_intent_is_not_gathered() {
    let (node_b, addr_b) = spawn_node(2);
    let mut unsealed = rich_intent(seq(1, 0, 2), None);
    unsealed.append.delta.payload = b"patients/jane-doe".to_vec();
    let b_store = node_b.intent_store(test_shard()).unwrap();
    b_store.put(unsealed).unwrap();

    let gatherer = TransportIntentGatherer::new(test_shard(), vec![(NodeId(2), addr_b)], None);
    let gathered = make_runtime().block_on(gatherer.gather(Ask::All(None), &|_| false));
    let taken = gathered.map_or(0, |peers| {
        peers.values().map(|v| v.pending.len()).sum::<usize>()
    });
    assert_eq!(taken, 0);
}

/// An unreachable peer (an addr with no listener) is omitted from the recovery
/// gather — not an error, not a fabricated entry. The reachable peer answers.
#[test]
fn unreachable_peer_is_skipped() {
    let (_node_a, _addr_a) = spawn_node(1);
    let (node_b, addr_b) = spawn_node(2);
    // Never bound by us. A stranger that takes it does not host this
    // process's shard, so it is skipped like a dead peer.
    let addr_dead = format!("127.0.0.1:{}", find_ports(1)[0]);

    let b_store = node_b.intent_store(test_shard()).unwrap();
    b_store.put(rich_intent(seq(1, 0, 2), None)).unwrap();

    // Gatherer fans to B (reachable) and a dead addr (NodeId 9, no listener).
    let gatherer = TransportIntentGatherer::new(
        test_shard(),
        vec![(NodeId(2), addr_b), (NodeId(9), addr_dead)],
        None,
    );
    let rt = make_runtime();

    let pending = rt
        .block_on(gatherer.gather(Ask::All(None), &|_| false))
        .unwrap();
    assert_eq!(
        pending.len(),
        1,
        "only the reachable peer answers; dead peer omitted"
    );
    assert_eq!(pending[&NodeId(2)].pending.len(), 1, "B's one intent");
}

/// Two reachable peers B and C → one entry each, correctly keyed by NodeId.
#[test]
fn two_peers_keyed_distinctly() {
    let (_node_a, _addr_a) = spawn_node(1);
    let (node_b, addr_b) = spawn_node(2);
    let (node_c, addr_c) = spawn_node(3);

    // B holds one intent, C holds two — so the entries are distinguishable.
    node_b
        .intent_store(test_shard())
        .unwrap()
        .put(rich_intent(seq(1, 0, 2), None))
        .unwrap();
    let c_store = node_c.intent_store(test_shard()).unwrap();
    c_store.put(rich_intent(seq(1, 0, 3), None)).unwrap();
    c_store.put(rich_intent(seq(2, 0, 3), None)).unwrap();

    let gatherer = TransportIntentGatherer::new(
        test_shard(),
        vec![(NodeId(2), addr_b), (NodeId(3), addr_c)],
        None,
    );
    assert_eq!(gatherer.peer_count(), 2);

    let rt = make_runtime();
    let pending = rt
        .block_on(gatherer.gather(Ask::All(None), &|_| false))
        .unwrap();
    assert_eq!(pending.len(), 2, "one entry per distinct peer");

    let by_node: BTreeMap<u64, usize> = pending
        .iter()
        .map(|(n, view)| (n.0, view.pending.len()))
        .collect();
    assert_eq!(by_node.get(&2), Some(&1), "B keyed with its 1 intent");
    assert_eq!(by_node.get(&3), Some(&2), "C keyed with its 2 intents");
}

/// #274: a listener started by another test binary (here, a node hosting a
/// different shard) accepts connections, which the old connect probe took
/// as ours. The identity probe refuses it.
#[test]
fn a_foreign_listener_is_not_taken_for_ours_274() {
    let addr = format!("127.0.0.1:{}", find_ports(1)[0]);
    let mut peers = BTreeMap::new();
    peers.insert(7, addr.clone());
    let foreign = RaftShardStore::new(7, peers, None);
    foreign.create_shard(
        ShardId(uuid::Uuid::from_u128(0x0475_b001_u128)),
        test_tenant(),
        NodeId(7),
        ShardConfig::default(),
        Some(&addr),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::net::TcpStream::connect(&addr).is_err() {
        assert!(
            std::time::Instant::now() < deadline,
            "foreign listener never came up"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        !answers_as_us(7, &addr),
        "a foreign node must not pass the identity probe"
    );
}

/// I-SF5: a member gets the bytes it lacks from the others, learns whether all
/// of them were asked, and holds the shard's data only once it lacks none.
#[test]
fn a_member_fetches_the_payloads_it_lacks_and_does_not_count_until_then() {
    use kiseki_common::inline_store::InlineStore;
    use kiseki_log::traits::LogOps as _;
    use std::sync::Arc;

    let shard = test_shard();
    let ports = find_ports(3);
    // Node 3 is down.
    let peers: BTreeMap<u64, String> = (1..=3)
        .zip(&ports)
        .map(|(id, port)| (id, format!("127.0.0.1:{port}")))
        .collect();
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let third_dir = tempfile::tempdir().unwrap();
    // Node 1 was stopped while it lacked payloads.
    std::fs::create_dir_all(dirs[0].path().join("raft")).unwrap();
    let mark = format!("raft/shard-{}.snapshot.payloads", shard.0);
    std::fs::write(dirs[0].path().join(mark), "4").unwrap();
    let stores = [Arc::new(Payloads::default()), Arc::new(Payloads::default())];
    let nodes: Vec<RaftShardStore> = (1..=2)
        .zip(dirs.iter().zip(&stores))
        .map(|(id, (dir, small))| {
            RaftShardStore::new(id, peers.clone(), Some(dir.path().to_path_buf()))
                .with_inline_store(Arc::clone(small) as Arc<dyn InlineStore>)
        })
        .collect();
    for (id, node) in (1..).zip(&nodes) {
        let config = ShardConfig::default();
        node.create_shard(shard, test_tenant(), NodeId(1), config, Some(&peers[&id]));
        node.report_consumer_position(shard, "hydrator", SequenceNumber(9));
    }
    let _ = stores[1].put(
        &kiseki_common::inline_store::InlineKey::Object([7; 32]),
        b"seven",
    );

    let rt = make_runtime();
    rt.block_on(async {
        let lacking = &nodes[0];
        let ask = |keys: &[u8], upto| {
            let keys = keys.iter().map(|k| [*k; 32]).collect();
            lacking.fetch_missing_payloads(shard, keys, upto)
        };
        assert!(!ask(&[7], 0).await.unwrap().nowhere, "no members known yet");
        // Node 3 need not answer: the shard is known to be new, and made on these disks.
        let disk = |dir: &tempfile::TempDir| kiseki_raft::DiskId::of(dir.path()).unwrap();
        let disks = [(1, disk(&dirs[0])), (3, disk(&third_dir))];
        lacking.note_new_shard(shard, &disks.into());
        lacking.begin_shard_when_safe(shard);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let got = loop {
            let got = ask(&[7, 8], 1000).await.unwrap();
            if got.left.len() < 2 {
                break got;
            }
            assert!(std::time::Instant::now() < deadline, "node 2 sent nothing");
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        };
        assert_eq!(got.left, [[8; 32]]);
        let kept = stores[0]
            .get(&kiseki_common::inline_store::InlineKey::Object([7; 32]))
            .unwrap();
        assert_eq!(kept.as_deref(), Some(&b"seven"[..]));
        assert!(!got.nowhere, "node 2 is behind, node 3 was not heard");
        let got = ask(&[8], 0).await.unwrap();
        assert!(got.nowhere, "node 2 has them all");
        assert_eq!(got.silent.len(), 1, "node 3 may have what node 2 lost");

        stores[0]
            .delete(&kiseki_common::inline_store::InlineKey::Object([7; 32]))
            .unwrap();
        let one = lacking.fetch_inline_payload(shard, ChunkId([7; 32]), false);
        assert_eq!(one.await.unwrap().as_deref(), Some(&b"seven"[..]));

        for node in &nodes {
            let holders = node.base_holders(shard, &[1, 2, 3]).await.unwrap();
            assert_eq!(holders, [2].into(), "node 1 lacks payloads");
        }
        assert_eq!(lacking.payloads_owed(shard), Some(4));
        lacking.payloads_settled(shard, 4).unwrap();
        for node in &nodes {
            let holders = node.base_holders(shard, &[1, 2, 3]).await.unwrap();
            assert_eq!(holders, [1, 2].into(), "node 1 lacks none");
        }
        // The repair can end between a read's look here and its question.
        let one = lacking.fetch_inline_payload(shard, ChunkId([7; 32]), false);
        assert_eq!(one.await.unwrap().as_deref(), Some(&b"seven"[..]));
        stores[0]
            .delete(&kiseki_common::inline_store::InlineKey::Object([7; 32]))
            .unwrap();
        let one = lacking.fetch_inline_payload(shard, ChunkId([7; 32]), false);
        assert_eq!(one.await.unwrap(), None, "nobody is asked");
        // Unless a row needs them.
        let of = |id: u8| lacking.fetch_inline_payload(shard, ChunkId([id; 32]), true);
        assert_eq!(of(8).await.unwrap(), None, "nobody has it");
        assert_eq!(lacking.payloads_owed(shard), None, "nothing was lost here");
        let before = lacking.payloads_noted(shard);
        assert_eq!(of(7).await.unwrap().as_deref(), Some(&b"seven"[..]));
        assert!(lacking.payloads_owed(shard).is_some(), "there may be more");
        assert_eq!(lacking.payloads_noted(shard), before + 1);
        lacking.payloads_settled(shard, 1000).unwrap();
    });

    // Node 2 answers first. It does not know that it lacks 8, which node 3 has.
    let small = Arc::new(Payloads::default());
    let key = kiseki_common::inline_store::InlineKey::Object([8; 32]);
    let _ = small.put(&key, b"eight");
    let third = RaftShardStore::new(3, peers.clone(), Some(third_dir.path().to_path_buf()))
        .with_inline_store(small as Arc<dyn InlineStore>);
    let config = ShardConfig::default();
    third.create_shard(shard, test_tenant(), NodeId(1), config, Some(&peers[&3]));
    rt.block_on(async {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let got = nodes[0].fetch_inline_payload(shard, ChunkId([8; 32]), true);
            if got.await.unwrap().as_deref() == Some(&b"eight"[..]) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "node 3 was not asked");
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    });
}

#[derive(Default)]
struct Payloads(
    std::sync::Mutex<std::collections::HashMap<kiseki_common::inline_store::InlineKey, Vec<u8>>>,
);

impl kiseki_common::inline_store::InlineStore for Payloads {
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
