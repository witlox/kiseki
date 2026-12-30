//! F-D7: chunks that no row ever named leave this node.
//!
//! A write stores its chunks before its row is in the log. If it dies between, or if the log refuses
//! it, nothing will ever name them, and [`kiseki_chunk_cluster::ReclaimSweep`] does not hear of
//! them: it frees what lost its rows. So a node remembers which of its chunks no row names, and
//! frees those of which it has been so for a day: ADR-030, amendment of 2026-12-30.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_chunk::dying::DyingChunks;
use kiseki_chunk::reclaim_fence::Cover;
use kiseki_chunk::AsyncChunkOps;
use kiseki_chunk_cluster::reclaim::{all_caught_up, all_decided, Moment};
use kiseki_chunk_cluster::slab_store::slab_id_as_chunk_id;
use kiseki_chunk_cluster::ShardSource;
use kiseki_common::ids::{ChunkId, SequenceNumber, ShardId};
use kiseki_common::ChunkRefLocation;
use kiseki_composition::composition::CompositionStore;
use kiseki_log::traits::LogOps;

use crate::cluster_control::ControlStateMachine;
use crate::small_reclaim::rows_caught_up;

/// For so long no row names a chunk before it is an orphan.
const DEFAULT_TTL: Duration = Duration::from_secs(24 * 3600);

/// Between two searches.
const BETWEEN: Duration = Duration::from_secs(600);

/// A read pin from before a search has ended after this long: it lasts 300 s at most, is counted in
/// steps, and lingers. The shards have decided long before on the writes from before it.
pub(crate) const PINS_END: Duration = Duration::from_secs(600);

/// After so long without a new part an upload is given up.
const DEFAULT_IDLE: Duration = Duration::from_secs(7 * 24 * 3600);

fn seconds_from_env(name: &str, default: Duration) -> Duration {
    let seconds = std::env::var(name).ok();
    let seconds = seconds.and_then(|s| s.parse().ok()).filter(|s| *s > 0);
    seconds.map_or(default, Duration::from_secs)
}

/// `KISEKI_ORPHAN_TTL_S`. It must be the same on every node: see [`ask_every`].
pub(crate) fn ttl_from_env() -> Duration {
    seconds_from_env("KISEKI_ORPHAN_TTL_S", DEFAULT_TTL)
}

/// `KISEKI_REPLACED_KEEP_S`, and the grace period of the chunks at least: a GET that has the id by
/// the name still reads the row (ADR-040 §D12).
pub(crate) fn replaced_keep_from_env(grace: Duration) -> Duration {
    seconds_from_env("KISEKI_REPLACED_KEEP_S", grace).max(grace)
}

/// `KISEKI_UPLOAD_IDLE_S`.
pub(crate) fn upload_idle_from_env() -> Duration {
    seconds_from_env("KISEKI_UPLOAD_IDLE_S", DEFAULT_IDLE)
}

/// How often a gateway asks for the parts of its open uploads: four times in the TTL. A longer TTL
/// here than elsewhere does not make it seldomer than the others' default needs.
pub(crate) fn ask_every(ttl: Duration) -> Duration {
    (ttl / 4).min(DEFAULT_TTL / 4)
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// When a search looked first, and up to where the objects' rows were those of each shard's log.
struct FirstLook {
    moment: Moment,
    rows_at: HashMap<ShardId, SequenceNumber>,
}

/// What came of an attempt to free.
#[derive(Debug, Eq, PartialEq)]
enum Step {
    Freed(u64),
    /// Not yet, and why.
    Wait(&'static str),
}

/// One per node.
pub(crate) struct OrphanSweep {
    pub(crate) log: Arc<dyn LogOps>,
    pub(crate) rows: Arc<CompositionStore>,
    pub(crate) local: Arc<dyn AsyncChunkOps>,
    /// The one that `local` was given.
    pub(crate) dying: Arc<DyingChunks>,
    pub(crate) shards: ShardSource,
    /// Which shards there are, whether this node hosts them or not.
    pub(crate) control: Option<Arc<ControlStateMachine>>,
    pub(crate) ttl: Duration,
    /// [`PINS_END`].
    pub(crate) pins_end: Duration,
    pub(crate) freed: prometheus::IntCounter,
}

impl OrphanSweep {
    pub(crate) fn spawn(self) {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(self.ttl.min(BETWEEN)).await;
                match self.round().await {
                    Ok(0) => {}
                    Ok(freed) => tracing::info!(freed, "chunks that no object ever had were freed"),
                    Err(e) => tracing::warn!(error = %e, "orphaned chunks: none is freed now"),
                }
            }
        });
    }

    /// One search. Returns how many chunks were freed.
    async fn round(&self) -> Result<u64, String> {
        if !self.log.counts_chunk_references() {
            // There are no rows of chunks, and all would look like orphans.
            return Ok(0);
        }
        // The chunks first: one that is named meanwhile is seen as named.
        let mut unnamed: HashSet<ChunkId> = self.local.list_chunk_ids().await.into_iter().collect();
        for shard in self.all_shards().await? {
            // Not those whose last object is gone. The other sweep frees them, but hears of each
            // once, and a write that died can have brought the bytes back since.
            for id in self.log.needed_chunks(shard).await.map_err(text)? {
                unnamed.remove(&id);
            }
        }
        self.dying.set_unnamed(&unnamed);
        let mut old = self.dying.unnamed_for(self.ttl);
        // The other sweep has these in hand: a mark from here would begin their grace anew.
        old.retain(|id| !self.dying.contains(id));
        if old.is_empty() || !self.local.may_reclaim(Cover::Holds).await {
            return Ok(0);
        }
        // An object's row names a slab, which has no row of its own.
        let moment = Moment::now(self.log.as_ref());
        let (slabs, rows_at) = self.named_by_objects(old.clone()).await?;
        let first_look = FirstLook { moment, rows_at };
        self.stays(&mut old, &slabs);
        if old.is_empty() {
            return Ok(0);
        }
        for id in &old {
            self.dying.mark(*id);
        }
        tokio::time::sleep(self.dying.grace()).await;
        let freed = self.finish(&mut old, &first_look).await;
        // What has got a row and lost it meanwhile is marked again by the sweep that saw it.
        for id in &old {
            self.dying.unmark(id);
        }
        freed
    }

    /// Those that a row names are not orphans, and are not asked about again for a day.
    fn stays(&self, ids: &mut Vec<ChunkId>, named: &HashSet<ChunkId>) {
        ids.retain(|id| {
            if named.contains(id) {
                self.dying.unmark(id);
                self.dying.renew(id);
            }
            !named.contains(id)
        });
    }

    async fn finish(&self, old: &mut Vec<ChunkId>, first_look: &FirstLook) -> Result<u64, String> {
        let began = Instant::now();
        loop {
            let why = match self.free(old, first_look).await? {
                Step::Freed(freed) => return Ok(freed),
                Step::Wait(why) => why,
            };
            if began.elapsed() >= self.pins_end {
                return Err(why.into());
            }
            let again = self.dying.grace().min(Duration::from_secs(60));
            tokio::time::sleep(again).await;
        }
    }

    async fn free(&self, old: &mut Vec<ChunkId>, first_look: &FirstLook) -> Result<Step, String> {
        // Whoever relies on one of them from here on has renewed its time.
        let then = Instant::now();
        if !self.local.may_reclaim(Cover::Holds).await {
            return Err("there is a hold, or this node lags behind the control plane".into());
        }
        let shards = self.all_shards().await?;
        let shards = all_caught_up(self.log.as_ref(), shards).await;
        let shards = shards.map_err(text)?;
        // A node that was away can bring back a write that nobody acknowledged, however old it is.
        // Before the rows are looked at: those of the ones that got in are there then.
        let decided = all_decided(self.log.as_ref(), &shards, first_look.moment).await;
        if !decided.map_err(text)? {
            return Ok(Step::Wait(
                "a shard can still take a write from before the search",
            ));
        }
        let mut named = HashSet::new();
        for shard in &shards {
            rows_caught_up(self.log.as_ref(), &self.rows, *shard).await?;
            named.extend(self.log.needed_chunks(*shard).await.map_err(text)?);
            let pin = self.log.lowest_pin(*shard).await.map_err(text)?;
            // I-V4: such a pin can ask for what was deleted since.
            let since = first_look.rows_at.get(shard);
            if pin.is_some_and(|pin| since.is_none_or(|since| pin < *since)) {
                return Ok(Step::Wait("a read pin is older than the search"));
            }
        }
        named.extend(self.named_by_objects(old.clone()).await?.0);
        self.stays(old, &named);
        let (mut freed, mut stay) = (0, 0);
        for id in old.iter() {
            match self.local.free_orphan(id, then, self.ttl).await {
                Ok(here) => {
                    let here = u64::from(here == Some(true));
                    freed += here;
                    self.freed.inc_by(here);
                }
                // This one is held, or cannot be freed now. The others can.
                Err(e) if self.local.may_reclaim(Cover::Holds).await => {
                    tracing::debug!(chunk = %id, error = %e, "an orphaned chunk stays");
                    stay += 1;
                }
                Err(e) => return Err(text(e)),
            }
        }
        if stay > 0 {
            tracing::warn!(stay, "orphaned chunks are held or cannot be freed now");
        }
        Ok(Step::Freed(freed))
    }

    /// The shards that this node hosts, if these are all.
    async fn all_shards(&self) -> Result<Vec<ShardId>, String> {
        let here = (self.shards)();
        if here.is_empty() {
            return Err("this node has no shard yet".into());
        }
        if let Some(control) = &self.control {
            let there = control.mapped_shards().await;
            if let Some(shard) = there.iter().find(|shard| !here.contains(shard)) {
                return Err(format!("shard {} is not here", shard.0));
            }
        }
        Ok(here)
    }

    /// Which of `ids` the objects' rows name, themselves or as a slab, and up to where they were
    /// the rows of each shard's log.
    async fn named_by_objects(
        &self,
        ids: Vec<ChunkId>,
    ) -> Result<(HashSet<ChunkId>, HashMap<ShardId, SequenceNumber>), String> {
        let (rows, shards) = (Arc::clone(&self.rows), (self.shards)());
        let look = move || {
            let ids: HashSet<ChunkId> = ids.into_iter().collect();
            let frozen = rows.with_storage_locked(|s| s.freeze()).map_err(text)?;
            let mut named = HashSet::new();
            let each = &mut |row: &kiseki_composition::Composition| {
                let slabs = row.chunk_locations.iter().filter_map(|at| match at {
                    ChunkRefLocation::Cold { slab_id, .. } => Some(slab_id_as_chunk_id(*slab_id)),
                    ChunkRefLocation::Hot { .. } => None,
                });
                let chunks = row.chunks.iter().map(|chunk| chunk.chunk_id);
                named.extend(chunks.chain(slabs).filter(|id| ids.contains(id)));
            };
            frozen.rows(each).map_err(text)?;
            let mut at = HashMap::new();
            for shard in shards {
                if let Some(applied) = frozen.applied(shard).map_err(text)? {
                    at.insert(shard, applied);
                }
            }
            Ok((named, at))
        };
        tokio::task::spawn_blocking(look).await.map_err(text)?
    }
}

#[cfg(test)]
mod tests;
