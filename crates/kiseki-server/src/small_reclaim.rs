//! I-SF6: a small object's bytes leave this node when nothing has needed them for a while.
//!
//! The bytes are kept by the id of their content, several objects can have the same, and the
//! log counts no reference to them (I-C2). So a node looks for what no row names, twice, with the
//! grace period of [`kiseki_chunk::dying`] between: ADR-030, amendment of 2026-12-30.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_chunk::reclaim_fence::Cover;
use kiseki_chunk::{ReclaimFence, SmallObjectStore};
use kiseki_chunk_cluster::reclaim::{all_caught_up, all_decided, Moment};
use kiseki_chunk_cluster::ShardSource;
use kiseki_common::ids::{ChunkId, SequenceNumber, ShardId};
use kiseki_composition::composition::CompositionStore;
use kiseki_log::traits::LogOps;

/// So many are freed while the writes wait.
const BATCH: usize = 1_000;

/// How long the hydrator may take to write what the log has.
const ROWS_LIMIT: Duration = Duration::from_secs(5);

/// When a round waits, how long, and when it is given up.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pace {
    /// From the end of a round to the next.
    pub(crate) between: Duration,
    /// Until what stood in the way is looked at again.
    pub(crate) again: Duration,
    /// A round that has waited so long since its first look ends.
    pub(crate) at_most: Duration,
    /// So many are looked at in one round. The next one begins at once if there were more.
    pub(crate) ids: usize,
}

impl Pace {
    pub(crate) fn from_env() -> Self {
        let between = std::env::var("KISEKI_SMALL_GC_INTERVAL_S").ok();
        let between = between.and_then(|s| s.parse().ok()).filter(|s| *s > 0);
        let between = Duration::from_secs(between.unwrap_or(3600));
        Self {
            between,
            again: between.min(Duration::from_secs(60)),
            at_most: Duration::from_secs(24 * 3600),
            ids: 1_000_000,
        }
    }
}

/// The ids that rows name. It says of a few others that it has them, and of none that it has that it
/// has not.
struct Named {
    bits: Vec<u64>,
    salt: [u64; 2],
}

/// 32 MiB.
const WORDS: usize = 1 << 22;

impl Named {
    fn empty(salt: [u64; 2]) -> Self {
        Self {
            bits: vec![0; WORDS],
            salt,
        }
    }

    fn places(&self, id: &ChunkId) -> [(usize, u64); 2] {
        // SplitMix64's last step: each bit of the id and of the salt moves the place.
        let mix = |mut x: u64| {
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            x ^ (x >> 31)
        };
        let word = |h, bytes: &[u8]| {
            let bytes = bytes.iter();
            mix(bytes.fold(0, |w, b| (w << 8) | u64::from(*b)) ^ h)
        };
        let all = |salt| id.0.chunks(8).fold(salt, word);
        self.salt.map(|salt| {
            let bit = all(salt) % (WORDS as u64 * 64);
            #[allow(clippy::cast_possible_truncation)] // below WORDS
            ((bit / 64) as usize, 1 << (bit % 64))
        })
    }

    fn add(&mut self, id: &ChunkId) {
        for (word, bit) in self.places(id) {
            self.bits[word] |= bit;
        }
    }

    fn may_have(&self, id: &ChunkId) -> bool {
        let places = self.places(id);
        places.iter().all(|(word, bit)| self.bits[*word] & bit != 0)
    }
}

/// What the first look found.
struct Found {
    ids: Vec<ChunkId>,
    /// There are others.
    more: bool,
    salt: [u64; 2],
}

/// The second look: from here on, whatever makes one of the ids needed again also stores its bytes.
struct Look {
    then: Instant,
    /// Up to where the rows were those of each shard's log.
    at: HashMap<ShardId, SequenceNumber>,
    /// How often rows had come past the log.
    noted: HashMap<ShardId, u64>,
}

impl Look {
    fn noted(&self, shard: ShardId) -> u64 {
        self.noted.get(&shard).copied().unwrap_or(0)
    }
}

/// Why nothing goes now.
#[derive(Debug, PartialEq, Eq)]
enum Not {
    /// The same look will do later.
    Yet(&'static str),
    /// Rows came that the look has not seen.
    Current,
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// One per node.
pub(crate) struct SmallSweep {
    pub(crate) log: Arc<dyn LogOps>,
    pub(crate) rows: Arc<CompositionStore>,
    pub(crate) small: Arc<SmallObjectStore>,
    pub(crate) fence: Arc<ReclaimFence>,
    pub(crate) shards: ShardSource,
    pub(crate) freed: prometheus::IntCounter,
}

impl SmallSweep {
    pub(crate) fn spawn(self, pace: Pace) {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(pace.between).await;
                loop {
                    match self.round(pace).await {
                        Ok((freed, more)) => {
                            if freed > 0 {
                                tracing::info!(
                                    freed,
                                    "bytes of small objects that nothing needs were freed"
                                );
                            }
                            // Those that stay for their false hits are other ones the next time.
                            if !(more && freed > 0) {
                                break;
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "small objects: a round ended without freeing all");
                            break;
                        }
                    }
                }
            }
        });
    }

    /// One round. Returns how many it freed, and whether there may be more.
    async fn round(&self, pace: Pace) -> Result<(u64, bool), String> {
        if !self.fence.reclaim_allowed(Cover::Holds) {
            tracing::debug!("small objects: none is freed while there is a hold");
            return Ok((0, false));
        }
        let found = Arc::new(self.first_look(pace.ids).await?);
        let began = Moment::now(self.log.as_ref());
        let mut done = 0;
        let end = if found.ids.is_empty() {
            Ok(())
        } else {
            tokio::time::sleep(self.small.dying().grace()).await;
            self.finish(&found, began, pace, &mut done).await
        };
        for id in &found.ids {
            self.small.dying().unmark(id);
        }
        end.map(|()| (done, found.more))
    }

    async fn finish(
        &self,
        found: &Arc<Found>,
        began: Moment,
        pace: Pace,
        done: &mut u64,
    ) -> Result<(), String> {
        let mut look = None;
        let mut left = found.ids.as_slice();
        loop {
            let why = if let Some(seen) = &look {
                match self.free(&mut left, seen, done).await? {
                    None => return Ok(()),
                    Some(Not::Yet(why)) => why.to_owned(),
                    Some(Not::Current) => {
                        look = None;
                        "rows came past the log".to_owned()
                    }
                }
            } else {
                match self.second_look(found, began).await {
                    Ok(seen) => {
                        look = Some(seen);
                        continue;
                    }
                    Err(why) => why,
                }
            };
            if began.at.elapsed() >= pace.at_most {
                return Err(why);
            }
            tracing::debug!(why, "small objects: none is freed now");
            tokio::time::sleep(pace.again).await;
        }
    }

    /// Marks what no row names.
    async fn first_look(&self, at_most: usize) -> Result<Found, String> {
        let (rows, small) = (Arc::clone(&self.rows), Arc::clone(&self.small));
        let look = move || {
            let salt = uuid::Uuid::new_v4().as_u64_pair();
            let salt = [salt.0, salt.1];
            let (named, _) = named(&rows, salt)?;
            let mut ids = Vec::new();
            let mut more = false;
            let unnamed = |id| {
                if !named.may_have(&id) {
                    more = ids.len() == at_most;
                    if !more {
                        ids.push(id);
                    }
                }
                !more
            };
            small.each_object(unnamed).map_err(text)?;
            for id in &ids {
                small.dying().mark(*id);
            }
            Ok(Found { ids, more, salt })
        };
        tokio::task::spawn_blocking(look).await.map_err(text)?
    }

    /// With all that was acknowledged before it: what is named now is not dying any more.
    async fn second_look(&self, found: &Arc<Found>, began: Moment) -> Result<Look, String> {
        if !self.fence.reclaim_allowed(Cover::Holds) {
            return Err("there is a hold, or this node lags behind the control plane".into());
        }
        let then = Instant::now();
        // Before the catching up: rows that were already on their way past the log then are waited for by it, and
        // for those that come later the count is another one.
        let noted = (self.shards)().into_iter();
        let noted = noted.map(|s| (s, self.log.payloads_noted(s))).collect();
        let shards = self.caught_up(began).await?;
        let (rows, small, found) = (
            Arc::clone(&self.rows),
            Arc::clone(&self.small),
            Arc::clone(found),
        );
        let look = move || {
            let (named, frozen) = named(&rows, found.salt)?;
            for id in found.ids.iter().filter(|id| named.may_have(id)) {
                small.dying().unmark(id);
            }
            let at = shards.into_iter().map(|shard| {
                let at = frozen.applied(shard).map_err(text)?;
                let at =
                    at.ok_or_else(|| format!("shard {}: its rows are ahead of its log", shard.0))?;
                Ok((shard, at))
            });
            at.collect::<Result<_, String>>()
        };
        let at = tokio::task::spawn_blocking(look).await.map_err(text)??;
        Ok(Look { then, at, noted })
    }

    /// The shards, when the rows here are those of all that was acknowledged until now, and of all
    /// that nobody acknowledged and is from before `began`.
    async fn caught_up(&self, began: Moment) -> Result<Vec<ShardId>, String> {
        let shards = all_caught_up(self.log.as_ref(), (self.shards)()).await;
        let shards = shards.map_err(text)?;
        // A write brings its bytes with it, however late it is. A copy or another name for them does not.
        let decided = all_decided(self.log.as_ref(), &shards, began).await;
        if !decided.map_err(text)? {
            return Err("a shard can still take a write from before the round".into());
        }
        for shard in &shards {
            rows_caught_up(self.log.as_ref(), &self.rows, *shard).await?;
        }
        Ok(shards)
    }

    /// Frees `left` from its beginning. `None`: all are dealt with.
    async fn free(
        &self,
        left: &mut &[ChunkId],
        look: &Look,
        done: &mut u64,
    ) -> Result<Option<Not>, String> {
        while !left.is_empty() {
            let (batch, rest) = left.split_at(left.len().min(BATCH));
            if let Some(why) = self.in_the_way(look).await? {
                return Ok(Some(why));
            }
            let (small, fence) = (Arc::clone(&self.small), Arc::clone(&self.fence));
            let (batch, then) = (batch.to_vec(), look.then);
            let freed = move || small.free_dying(&batch, then, &fence);
            let freed = tokio::task::spawn_blocking(freed).await.map_err(text)?;
            let Some(freed) = freed.map_err(text)? else {
                return Ok(Some(Not::Yet(
                    "there is a hold, or this node lags behind the control plane",
                )));
            };
            *done += freed;
            self.freed.inc_by(freed);
            *left = rest;
            // Rows that came past the log just now may name some of these, and whoever looks for what is
            // missing may have looked before they went: it looks again.
            for shard in (self.shards)() {
                if self.log.payloads_noted(shard) != look.noted(shard) {
                    let tip = self.log.shard_health(shard).await.map_err(text)?.tip;
                    self.log.owe_payloads(shard, tip).map_err(text)?;
                }
            }
        }
        Ok(None)
    }

    /// What has changed since the look that matters.
    async fn in_the_way(&self, look: &Look) -> Result<Option<Not>, String> {
        for shard in (self.shards)() {
            // Those rows did not store any bytes.
            if self.log.payloads_noted(shard) != look.noted(shard) {
                return Ok(Some(Not::Current));
            }
            // I-V4: a pin from before the look can ask for what was deleted by then. What a later one
            // can ask for was named in the look, or stored after it.
            let pin = self.log.lowest_pin(shard).await.map_err(text)?;
            if pin.is_some_and(|pin| look.at.get(&shard).is_some_and(|at| pin < *at)) {
                return Ok(Some(Not::Yet("a read pin is older than the look")));
            }
        }
        Ok(None)
    }
}

/// All ids in rows of any shard, and the state that they were read from.
fn named(
    rows: &CompositionStore,
    salt: [u64; 2],
) -> Result<(Named, Arc<dyn kiseki_composition::persistent::Frozen>), String> {
    let frozen = rows.with_storage_locked(|s| s.freeze()).map_err(text)?;
    let mut named = Named::empty(salt);
    let all = &mut |row: &kiseki_composition::Composition| {
        row.chunks
            .iter()
            .for_each(|chunk| named.add(&chunk.chunk_id));
    };
    frozen.rows(all).map_err(text)?;
    Ok((named, frozen))
}

/// Until the rows of the shard have what this node's log has now.
pub(crate) async fn rows_caught_up(
    log: &dyn LogOps,
    rows: &CompositionStore,
    shard: ShardId,
) -> Result<(), String> {
    let tip = log.shard_health(shard).await.map_err(text)?.tip;
    let deadline = Instant::now() + ROWS_LIMIT;
    loop {
        let here = rows.with_storage_locked(|s| {
            Ok::<_, String>((
                s.last_applied_seq(shard).map_err(text)?,
                s.halted(shard).map_err(text)?,
            ))
        })?;
        match here {
            (_, true) => return Err(format!("shard {}: its hydrator has halted", shard.0)),
            (at, false) if at >= tip => return Ok(()),
            _ if Instant::now() >= deadline => {
                return Err(format!("shard {}: its rows are behind its log", shard.0));
            }
            _ => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
