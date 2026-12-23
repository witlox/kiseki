//! Chunks this node is about to free (I-C2).
//!
//! A chunk's references are counted per shard, in the replicated chunk
//! rows, and its bytes are one copy per node. So a node frees its copy only
//! when no shard has a live row for it. Between that finding and the free
//! lies a grace period, in which the chunk is *dying*.
//!
//! A write relies on bytes before its row is in the log: bytes a node just
//! received, or said it holds. Either restarts the grace period, so a node
//! keeps what it said it has for a whole period after it said so. The writer
//! measures its side with a [`Stopwatch`]: if its row took longer than
//! [`ASK_AGAIN_AFTER`], it asks again before it acknowledges.

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime};

use kiseki_common::ids::ChunkId;

/// How long a chunk stays dying.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(300);

/// A write asks again after this long, or after half this node's own grace
/// period if that is shorter.
pub const ASK_AGAIN_AFTER: Duration = Duration::from_secs(60);

/// The shortest grace period that is safe whatever the other nodes have.
pub const SAFE_GRACE: Duration = Duration::from_secs(120);

/// Shared by the node's chunk store and the sweep that frees.
///
/// Its lock is taken inside the chunk store's, never around it.
#[derive(Debug)]
pub struct DyingChunks {
    grace: Duration,
    since: parking_lot::Mutex<HashMap<ChunkId, Instant>>,
}

impl DyingChunks {
    /// No chunk is dying yet.
    #[must_use]
    pub fn new(grace: Duration) -> Self {
        Self {
            grace,
            since: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    /// No shard referenced the chunk just now: its grace period begins.
    pub fn mark(&self, chunk_id: ChunkId) {
        self.since.lock().insert(chunk_id, Instant::now());
    }

    /// A shard references the chunk again, or it is freed.
    pub fn unmark(&self, chunk_id: &ChunkId) {
        self.since.lock().remove(chunk_id);
    }

    /// Whether the chunk may be freed soon.
    #[must_use]
    pub fn contains(&self, chunk_id: &ChunkId) -> bool {
        self.since.lock().contains_key(chunk_id)
    }

    /// A write may rely on the chunk from now on: its bytes arrive (called
    /// before they are stored), or this node says that it holds them (called
    /// under the store's lock).
    pub fn renew(&self, chunk_id: &ChunkId) {
        if let Some(since) = self.since.lock().get_mut(chunk_id) {
            *since = Instant::now();
        }
    }

    /// Whether the chunk is dying and its grace period was over at `then`.
    #[must_use]
    pub fn is_due(&self, chunk_id: &ChunkId, then: Instant) -> bool {
        let since = self.since.lock();
        since.get(chunk_id).is_some_and(|at| self.over(*at, then))
    }

    /// The chunks whose grace period was over at `then`.
    #[must_use]
    pub fn due(&self, then: Instant) -> Vec<ChunkId> {
        let since = self.since.lock();
        let over = since.iter().filter(|(_, at)| self.over(**at, then));
        over.map(|(id, _)| *id).collect()
    }

    fn over(&self, since: Instant, then: Instant) -> bool {
        // `None`: it began after `then`.
        let passed = then.checked_duration_since(since);
        passed.is_some_and(|passed| passed >= self.grace)
    }
}

/// Time since a write first relied on a chunk. `Instant` stands still while
/// the machine is suspended, so the wall clock counts too, and the longer
/// one decides.
#[derive(Clone, Copy, Debug)]
pub struct Stopwatch {
    steady: Instant,
    wall: SystemTime,
}

impl Stopwatch {
    /// From now on.
    #[must_use]
    pub fn start() -> Self {
        Self {
            steady: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    /// The longer of the two clocks' answers.
    #[must_use]
    pub fn elapsed(&self) -> Duration {
        let wall = self.wall.elapsed().unwrap_or_default();
        self.steady.elapsed().max(wall)
    }
}
