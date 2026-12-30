//! The chunk stores of a cluster in one process.
#![allow(dead_code)] // Each test binary uses part of it.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

use kiseki_chunk::persistent_store::PersistentChunkStore;
use kiseki_chunk::{AsyncChunkOps, FragmentSet, StoredSet, WHOLE_COPY};
use kiseki_chunk_cluster::ec::EcStrategy;
use kiseki_chunk_cluster::peer::{FabricPeer, FabricPeerError};
use kiseki_chunk_cluster::{ClusterCfg, ClusteredChunkStore};
use kiseki_common::ids::{ChunkId, OrgId};
use kiseki_crypto::envelope::Envelope;

/// Nodes in one process. Each has a chunk store of its own and reaches those
/// of the others as peers, unless they are away.
pub struct Nodes {
    locals: Vec<Arc<dyn AsyncChunkOps>>,
    away: Arc<Mutex<HashSet<usize>>>,
    ec: EcStrategy,
    pub min_acks: usize,
    /// Fragments that nodes were sent.
    pub puts: Arc<AtomicUsize>,
    /// So many of the next whole copies sent to a peer are gone before anyone
    /// asks for them. A peer that has said it holds one keeps it.
    pub freed_soon: Arc<Mutex<usize>>,
    _dir: tempfile::TempDir,
}

struct NodePeer {
    name: String,
    index: usize,
    local: Arc<dyn AsyncChunkOps>,
    away: Arc<Mutex<HashSet<usize>>>,
    puts: Arc<AtomicUsize>,
    freed_soon: Arc<Mutex<usize>>,
}

impl NodePeer {
    fn reach(&self) -> Result<(), FabricPeerError> {
        if self.away.lock().unwrap().contains(&self.index) {
            return Err(FabricPeerError::Unavailable("away".into()));
        }
        Ok(())
    }
}

/// As `ClusterChunkServer` answers.
#[async_trait::async_trait]
impl FabricPeer for NodePeer {
    fn name(&self) -> &str {
        &self.name
    }
    async fn put_fragment(
        &self,
        _id: ChunkId,
        index: u32,
        _tenant: OrgId,
        pool: String,
        envelope: Envelope,
    ) -> Result<bool, FabricPeerError> {
        self.reach()?;
        self.puts.fetch_add(1, SeqCst);
        if index == WHOLE_COPY {
            {
                let mut left = self.freed_soon.lock().unwrap();
                if *left > 0 {
                    *left -= 1;
                    return Ok(true);
                }
            }
            let put = self.local.write_chunk(envelope, &pool).await;
            return put.map_err(|e| FabricPeerError::Unavailable(e.to_string()));
        }
        let put = self.local.write_fragment(index, envelope, &pool);
        put.await.unwrap();
        Ok(true)
    }
    async fn get_fragment(
        &self,
        id: ChunkId,
        index: u32,
        set: Option<FragmentSet>,
    ) -> Result<Envelope, FabricPeerError> {
        self.reach()?;
        let there = if index == WHOLE_COPY {
            self.local.read_chunk(&id, None).await
        } else {
            self.local.read_fragment(&id, index, set).await
        };
        there.map_err(|_| FabricPeerError::NotFound)
    }
    async fn delete_fragment(
        &self,
        id: ChunkId,
        _index: u32,
        _tenant: OrgId,
    ) -> Result<bool, FabricPeerError> {
        self.reach()?;
        Ok(matches!(self.local.decrement_refcount(&id).await, Ok(0)))
    }
    async fn fragment_sets(
        &self,
        id: ChunkId,
        index: u32,
    ) -> Result<Vec<StoredSet>, FabricPeerError> {
        self.reach()?;
        Ok(self.local.fragment_sets(&id, index).await)
    }
}

impl Nodes {
    pub fn new(n: usize, min_acks: usize, ec: EcStrategy) -> Self {
        let dir = tempfile::tempdir().unwrap();
        // As production: the store in memory cannot tell what an EC writer has.
        let local = |i: usize| {
            let at = dir.path().join(i.to_string());
            std::fs::create_dir(&at).unwrap();
            let store = PersistentChunkStore::init(&at.join("device"), &at.join("meta"), 64 << 20);
            kiseki_chunk::arc_async(store.unwrap())
        };
        Self {
            locals: (0..n).map(local).collect(),
            away: Arc::default(),
            ec,
            min_acks,
            puts: Arc::default(),
            freed_soon: Arc::default(),
            _dir: dir,
        }
    }

    fn peer(&self, index: usize) -> NodePeer {
        NodePeer {
            name: format!("node-{}", index + 1),
            index,
            local: Arc::clone(&self.locals[index]),
            away: Arc::clone(&self.away),
            puts: Arc::clone(&self.puts),
            freed_soon: Arc::clone(&self.freed_soon),
        }
    }

    /// The chunk store of node `at`, and the ids of all nodes.
    pub fn store(&self, at: usize) -> (Arc<dyn AsyncChunkOps>, Vec<u64>) {
        let ids: Vec<u64> = (1..=self.locals.len() as u64).collect();
        let cfg = ClusterCfg::new(OrgId(uuid::Uuid::nil()), "default")
            .with_self_node_id(at as u64 + 1)
            .with_min_acks(self.min_acks)
            .with_ec_strategy(self.ec)
            .with_cluster_nodes(ids.clone());
        let others = (0..self.locals.len()).filter(|i| *i != at);
        let peers = others.map(|i| Arc::new(self.peer(i)) as Arc<dyn FabricPeer>);
        let store = ClusteredChunkStore::new(Arc::clone(&self.locals[at]), peers.collect(), cfg);
        (Arc::new(store), ids)
    }

    /// Only the nodes in `there` answer.
    pub fn only(&self, there: &[usize]) {
        let all = 0..self.locals.len();
        *self.away.lock().unwrap() = all.filter(|i| !there.contains(i)).collect();
    }

    pub fn all(&self) {
        self.away.lock().unwrap().clear();
    }

    /// Node `at` frees its copy of `id`.
    pub async fn free(&self, at: usize, id: &ChunkId) {
        self.locals[at].delete_chunk_force(id).await.unwrap();
    }

    /// Every node's device fills up with other data.
    pub async fn fill(&self) {
        let other = |size| Envelope {
            chunk_id: ChunkId([0xEE; 32]),
            ciphertext: vec![1; size],
            auth_tag: [0; 16],
            nonce: [0; 12],
            system_epoch: kiseki_common::tenancy::KeyEpoch(1),
            tenant_epoch: None,
            tenant_wrapped_material: None,
        };
        for local in &self.locals {
            let mut index = 0;
            for size in [1 << 20, 1 << 16, 1 << 12] {
                let put = |i| local.write_fragment(i, other(size), "default");
                while put(index).await.is_ok() {
                    index += 1;
                }
            }
        }
    }

    /// How many nodes hold data of `id`.
    pub async fn holders(&self, id: &ChunkId) -> usize {
        let mut n = 0;
        for i in 0..self.locals.len() {
            let peer = self.peer(i);
            for index in (0..).take(self.locals.len()).chain([WHOLE_COPY]) {
                if peer.local.holds_fragment(id, index).await {
                    n += 1;
                    break;
                }
            }
        }
        n
    }
}
