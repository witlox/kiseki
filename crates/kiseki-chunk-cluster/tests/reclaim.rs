//! I-C2: a node frees its copy of a chunk only when no shard has a live row
//! for it, on a real log with two shards.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use kiseki_chunk::dying::DyingChunks;
use kiseki_chunk::persistent_store::PersistentChunkStore;
use kiseki_chunk::{AsyncChunkOps, Held, ReclaimFence, SyncBridge, WHOLE_COPY};
use kiseki_chunk_cluster::ReclaimSweep;
use kiseki_common::ids::{ChunkId, ChunkRef, NodeId, OrgId, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::envelope::Envelope;
use kiseki_log::delta::OperationType;
use kiseki_log::raft_store::NewChunkMeta;
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::{AppendChunkAndDeltaRequest, AppendDeltaRequest, LogOps};
use kiseki_log::RaftShardStore;

const GRACE: Duration = Duration::from_millis(400);
const CHUNK: ChunkId = ChunkId([7; 32]);

fn tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(7))
}

fn shard(n: u128) -> ShardId {
    ShardId(uuid::Uuid::from_u128(n))
}

fn envelope() -> Envelope {
    Envelope {
        chunk_id: CHUNK,
        ciphertext: vec![7; 8192],
        auth_tag: [0; 16],
        nonce: [0; 12],
        system_epoch: KeyEpoch(1),
        tenant_epoch: None,
        tenant_wrapped_material: None,
    }
}

struct Node {
    log: Arc<RaftShardStore>,
    local: Arc<dyn AsyncChunkOps>,
    sweep: ReclaimSweep,
    fence: Arc<ReclaimFence>,
    _dir: tempfile::TempDir,
}

impl Node {
    /// One node that leads shards 1 and 2 and holds the chunk.
    fn start(rt: &tokio::runtime::Runtime) -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = port.local_addr().unwrap().to_string();
        drop(port);
        let peers = BTreeMap::from([(1, addr.clone())]);
        let log = Arc::new(RaftShardStore::new(1, peers, None));
        for (n, addr) in [(1, Some(addr.as_str())), (2, None)] {
            log.create_shard(shard(n), tenant(), NodeId(1), ShardConfig::default(), addr);
            log.initialize_shard(shard(n)).expect("initialize");
        }
        let dir = tempfile::tempdir().unwrap();
        let (device, meta) = (dir.path().join("device"), dir.path().join("meta"));
        let store = PersistentChunkStore::init(&device, &meta, 16 << 20).unwrap();
        let dying = Arc::new(DyingChunks::new(GRACE));
        let fence = Arc::new(ReclaimFence::open_without_holds());
        let local: Arc<dyn AsyncChunkOps> = Arc::new(
            SyncBridge::new(store)
                .with_dying(Arc::clone(&dying))
                .with_reclaim_fence(Arc::clone(&fence)),
        );
        let sweep = ReclaimSweep::new(
            Arc::clone(&log) as _,
            Arc::clone(&local),
            dying,
            Arc::new(|| vec![shard(1), shard(2)]),
        );
        rt.block_on(async {
            local.write_chunk(envelope(), "default").await.unwrap();
            let fragment = local.write_fragment(3, envelope(), "default");
            fragment.await.unwrap();
            for n in [1, 2] {
                while log.read_barrier(shard(n)).await.is_err() {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        });
        Self {
            log,
            local,
            sweep,
            fence,
            _dir: dir,
        }
    }

    async fn create(&self, on: u8) {
        let delta = AppendDeltaRequest {
            shard_id: shard(on.into()),
            tenant_id: tenant(),
            operation: OperationType::Create,
            timestamp: kiseki_common::time::DeltaTimestamp {
                hlc: kiseki_common::time::HybridLogicalClock {
                    physical_ms: 1,
                    logical: 0,
                    node_id: NodeId(1),
                },
                wall: kiseki_common::time::WallTime {
                    millis_since_epoch: 1,
                    timezone: "UTC".into(),
                },
                quality: kiseki_common::time::ClockQuality::Ntp,
            },
            hashed_key: [on; 32],
            chunk_refs: vec![ChunkRef::new(CHUNK, Vec::new())],
            payload: Vec::new(),
            has_inline_data: false,
        };
        let new_chunks = vec![NewChunkMeta {
            chunk_id: CHUNK.0,
            placement: vec![1],
            original_len: 8192,
        }];
        let request = AppendChunkAndDeltaRequest {
            delta,
            new_chunks,
            inline_payloads: Vec::new(),
        };
        self.log.append_chunk_and_delta(request).await.unwrap();
    }

    async fn delete(&self, on: u8) {
        let released = self
            .log
            .decrement_chunk_refcount(shard(on.into()), tenant(), CHUNK);
        released.await.unwrap();
    }

    async fn sweep(&self) -> u64 {
        self.sweep.run_once().await.unwrap()
    }

    async fn has_bytes(&self) -> bool {
        self.local.read_chunk(&CHUNK, None).await.is_ok()
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn a_chunk_goes_only_when_no_shard_references_it() {
    let rt = runtime();
    let node = Node::start(&rt);
    rt.block_on(async {
        node.create(1).await;
        node.create(2).await;
        node.delete(1).await;
        for _ in 0..3 {
            assert_eq!(node.sweep().await, 0);
            tokio::time::sleep(GRACE).await;
        }
        assert!(node.has_bytes().await, "shard 2 references it");

        node.delete(2).await;
        assert_eq!(node.sweep().await, 0, "its grace period begins");
        assert!(node.has_bytes().await, "reads that began before go on");
        tokio::time::sleep(GRACE).await;
        assert_eq!(node.sweep().await, 1);
        assert!(!node.has_bytes().await);
        assert_eq!(node.local.list_fragments(&CHUNK).await, Vec::<u32>::new());
    });
}

/// A node that says it has a chunk keeps it for a grace period from then on,
/// whichever way it was asked. The row a write makes meanwhile keeps it.
#[test]
fn a_node_keeps_what_it_said_it_has() {
    let rt = runtime();
    let node = Node::start(&rt);
    rt.block_on(async {
        node.create(1).await;
        node.delete(1).await;
        node.sweep().await;
        for way in 0..5 {
            tokio::time::sleep(GRACE).await;
            let said = match way {
                0 => node.local.is_held(&CHUNK).await == Held::Yes,
                1 => node.local.holds_fragment(&CHUNK, WHOLE_COPY).await,
                2 => node.local.holds_fragment(&CHUNK, 3).await,
                3 => {
                    let n = node.local.try_increment_if_exists(&CHUNK).await;
                    n.unwrap().is_some()
                }
                // Bytes that arrive say the same.
                _ => node.local.write_chunk(envelope(), "default").await.is_ok(),
            };
            assert!(said, "way {way}");
            let then = std::time::Instant::now();
            let freed = node
                .local
                .free_dying(kiseki_chunk::Cover::Holds, &CHUNK, then);
            assert_eq!(freed.await.unwrap(), None);
            assert_eq!(node.sweep().await, 0, "way {way}");
        }
        assert!(node.has_bytes().await);
        node.create(2).await;
        tokio::time::sleep(GRACE).await;
        assert_eq!(node.sweep().await, 0);
        assert!(node.has_bytes().await, "referenced again");
    });
}

/// A pass frees only what was due when it looked at the rows, however long it
/// takes.
#[test]
fn a_slow_pass_does_not_free_what_was_asked_for_meanwhile() {
    let rt = runtime();
    let node = Node::start(&rt);
    rt.block_on(async {
        node.create(1).await;
        node.delete(1).await;
        node.sweep().await;
        tokio::time::sleep(GRACE).await;
        let looked = std::time::Instant::now();
        assert_eq!(node.local.is_held(&CHUNK).await, Held::Yes);
        tokio::time::sleep(GRACE).await;
        let freed = node
            .local
            .free_dying(kiseki_chunk::Cover::Holds, &CHUNK, looked);
        assert_eq!(freed.await.unwrap(), None);
        assert!(node.has_bytes().await);
        let now = std::time::Instant::now();
        let freed = node
            .local
            .free_dying(kiseki_chunk::Cover::Holds, &CHUNK, now);
        assert_eq!(freed.await.unwrap(), Some(true));
    });
}

/// Once freed, no answer says otherwise, and new bytes stay.
#[test]
fn a_freed_chunk_is_not_held() {
    let rt = runtime();
    let node = Node::start(&rt);
    rt.block_on(async {
        node.create(1).await;
        node.delete(1).await;
        node.sweep().await;
        tokio::time::sleep(GRACE).await;
        assert_eq!(node.sweep().await, 1);
        assert_eq!(node.local.is_held(&CHUNK).await, Held::No);
        assert!(!node.local.holds_fragment(&CHUNK, 3).await);
        node.local.write_chunk(envelope(), "default").await.unwrap();
        tokio::time::sleep(GRACE).await;
        assert_eq!(node.sweep().await, 0);
        assert!(node.has_bytes().await);
    });
}

/// I-C2b: under a retention hold nothing is freed, and what is due goes once
/// the hold is released.
#[test]
fn a_hold_postpones_the_sweep() {
    let rt = runtime();
    let node = Node::start(&rt);
    rt.block_on(async {
        node.create(1).await;
        node.delete(1).await;
        node.sweep().await;
        node.fence.set_held(1);
        tokio::time::sleep(GRACE).await;
        assert_eq!(node.sweep().await, 0);
        assert!(node.has_bytes().await);
        node.fence.set_held(0);
        assert_eq!(node.sweep().await, 1);
    });
}
