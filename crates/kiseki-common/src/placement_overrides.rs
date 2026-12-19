//! Relocated chunk placements (D28k, `I-N5`).
//!
//! A chunk's placement is computed by rendezvous hashing over the
//! cluster's nodes. A drain moves fragments off the draining node and
//! records the new placement in the shard's `cluster_chunk_state`
//! (`RelocateChunkFragment`). The chunk read path knows only the chunk
//! id, not the tenant or shard that row lives in, so each node keeps this
//! index: the log state machine writes every relocated placement into it
//! on apply, and the chunk store reads it before computing a placement.
//!
//! Every node hosts every shard (D28g stage 1), so each node's index
//! covers every relocation it has applied.

use std::collections::HashMap;
use std::sync::RwLock;

use crate::ids::ChunkId;
use crate::locks::LockOrDie;

/// Per-node map from chunk id to its relocated placement.
#[derive(Debug, Default)]
pub struct PlacementOverrides {
    inner: RwLock<HashMap<ChunkId, Vec<u64>>>,
}

impl PlacementOverrides {
    /// An empty index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record `placement` as the chunk's current placement.
    pub fn set(&self, chunk_id: ChunkId, placement: Vec<u64>) {
        self.inner
            .write()
            .lock_or_die("placement_overrides.set")
            .insert(chunk_id, placement);
    }

    /// The relocated placement, if the chunk was ever relocated.
    #[must_use]
    pub fn get(&self, chunk_id: &ChunkId) -> Option<Vec<u64>> {
        self.inner
            .read()
            .lock_or_die("placement_overrides.get")
            .get(chunk_id)
            .cloned()
    }

    /// Number of relocated chunks known to this node.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner
            .read()
            .lock_or_die("placement_overrides.len")
            .len()
    }

    /// Whether no chunk was relocated.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_set_placement_is_returned_and_replaced() {
        let o = PlacementOverrides::new();
        let c = ChunkId([7; 32]);
        assert_eq!(o.get(&c), None);
        o.set(c, vec![1, 2, 4]);
        assert_eq!(o.get(&c), Some(vec![1, 2, 4]));
        o.set(c, vec![1, 5, 4]);
        assert_eq!(o.get(&c), Some(vec![1, 5, 4]));
        assert_eq!(o.len(), 1);
    }
}
