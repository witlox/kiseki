//! What each member of a shard does with its own copy of it when old system keys are retired
//! (ADR-003 Rev 3, "Retiring an epoch", step 5): the log lets go of what is sealed under them, and
//! then the small objects are sealed again.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_chunk::SmallObjectStore;
use kiseki_chunk_cluster::reclaim::{all_decided, Moment};
use kiseki_chunk_cluster::reseal::{CannotSeal, Resealer, Sealing};
use kiseki_chunk_cluster::ShardSource;
use kiseki_common::ids::{ChunkId, ChunkRef, CompositionId, OrgId, ShardId};
use kiseki_common::ChunkRefLocation;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::Composition;
use kiseki_control::iam::wall_clock_ms;
use kiseki_crypto::envelope::Envelope;
use kiseki_keymanager::keyserver_client::Retiring;
use kiseki_log::old_keys::{may_be_old_object, StillOld};
use kiseki_log::traits::LogOps;
use tokio::sync::watch;

use super::count::Seen;
use super::{IDLE, PAGE};

const TAKEN_BACK: &str = "it was taken back";

/// So many small objects are kept in mind at once.
pub(crate) const AT_ONCE: usize = 1 << 20;

/// The small objects are read this much at a time, and each time takes [`PART_TAKES`] or longer, so
/// that the clients get most of the disk.
const PART: usize = 64 << 20;
const PART_TAKES: Duration = Duration::from_secs(1);

/// What a client sent is sealed before its write has a sequence. It has one so long after that, or
/// the write has failed. The gateway waits for room for up to 5 s, for a split for up to 10 s, and
/// then once more for room.
pub(crate) const LATE: Duration = Duration::from_secs(30);

/// A node with nothing left looks at its small objects again after this. Before that only if
/// something can have brought an old one.
const LOOKS_AGAIN: Duration = Duration::from_secs(24 * 3600);

/// One per node.
pub(crate) struct OwnCopy {
    pub(crate) log: Arc<dyn LogOps + Send + Sync>,
    pub(crate) rows: Arc<CompositionStore>,
    pub(crate) small: Option<Arc<SmallObjectStore>>,
    pub(crate) resealer: Arc<Resealer>,
    pub(crate) sealing: Arc<dyn Sealing>,
    /// All shards that this node is a member of.
    pub(crate) hosts: ShardSource,
    pub(crate) retiring: watch::Receiver<Option<Retiring>>,
    /// Between two passes while something is left.
    pub(crate) between: Duration,
    /// See [`LATE`] and [`AT_ONCE`].
    pub(crate) late: Duration,
    pub(crate) at_once: usize,
    /// Whether the system disk has room for a snapshot of a shard.
    pub(crate) has_room: Arc<dyn Fn() -> bool + Send + Sync>,
    pub(crate) sealed_again: prometheus::IntCounter,
    pub(crate) shards_left: prometheus::IntGauge,
    pub(crate) small_left: prometheus::IntGauge,
    /// What each pass found, for the count.
    pub(crate) seen: watch::Sender<Option<Seen>>,
}

/// What a pass found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Left {
    /// Those whose log still has something, or whose log cannot be asked.
    pub(super) shards: Vec<(ShardId, Option<StillOld>)>,
    /// `None`: not looked at, since a log that is replayed can bring some back.
    pub(super) small: Option<u64>,
    /// Others whose tenant was crypto-shredded. They stand in nobody's way.
    pub(super) of_shredded: u64,
    /// Of the small objects that is only a guess: some are on their way, and nobody has seen an old one.
    pub(super) is_guess: bool,
    /// Why, of one of them.
    pub(super) why: Option<String>,
}

impl Left {
    fn is_nothing(&self) -> bool {
        self.shards.is_empty() && self.small == Some(0)
    }
}

/// How far it is with a request.
struct Work {
    request: Retiring,
    /// All nodes sealed under a later key then.
    agreed: Option<Instant>,
    /// What was sealed before that has its sequence by then.
    since: Option<Moment>,
    /// The last look at the small objects, if it found none.
    none: Option<NoneLeft>,
    left: Option<Left>,
    /// So many passes one after the other found the same.
    in_vain: u32,
    /// The last pass took so long.
    took: Duration,
}

/// No small object stood in the way.
#[derive(Clone)]
struct NoneLeft {
    at: Instant,
    /// The same, ms since the epoch.
    at_ms: u64,
    of_shredded: u64,
    of: Vec<ShardId>,
    /// See [`OwnCopy::on_their_way`].
    noted: u64,
}

impl OwnCopy {
    pub(crate) fn spawn(mut self) {
        tokio::spawn(async move {
            let mut work: Option<Work> = None;
            loop {
                let request = *self.retiring.borrow_and_update();
                let Some(request) = request else {
                    work = None;
                    self.seen.send_replace(None);
                    self.shards_left.set(0);
                    self.small_left.set(0);
                    if self.retiring.changed().await.is_err() {
                        return;
                    }
                    continue;
                };
                let before = work.take().filter(|w| w.request == request);
                let mut now = before.unwrap_or_else(|| {
                    // It is not known how many there are, but not that there are none.
                    self.shards_left.set(1);
                    self.small_left.set(1);
                    Work {
                        request,
                        agreed: None,
                        since: None,
                        none: None,
                        left: None,
                        in_vain: 0,
                        took: Duration::ZERO,
                    }
                });
                let hosted = (self.hosts)();
                let began = Instant::now();
                self.go_on(&mut now, &hosted).await;
                now.took = began.elapsed();
                self.pause(&now, &hosted).await;
                work = Some(now);
            }
        });
    }

    /// One pass.
    async fn go_on(&self, work: &mut Work, hosted: &[ShardId]) {
        let waited = work.since.is_none();
        let began_ms = wall_clock_ms();
        let left = self.pass(work, hosted).await;
        let left = left.unwrap_or_else(|why| Left {
            shards: hosted.iter().map(|shard| (*shard, None)).collect(),
            why: Some(why),
            ..Left::default()
        });
        let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
        self.shards_left.set(count(left.shards.len()));
        // It is not known how many there are, but not that there are none.
        let small = left
            .small
            .map_or(1, |n| i64::try_from(n).unwrap_or(i64::MAX));
        self.small_left.set(small);
        let is_same = work.left.as_ref() == Some(&left);
        // Now the shards can decide, which they do soon.
        let is_later = waited && work.since.is_some();
        work.in_vain = if is_same && !is_later {
            work.in_vain + 1
        } else {
            0
        };
        if !is_same {
            let (id, up_to) = (work.request.id, work.request.up_to.0);
            let why = left.why.as_deref().unwrap_or_default();
            tracing::info!(
                %id, up_to, shards = ?left.shards, small = ?left.small,
                of_shredded = left.of_shredded, why,
                "retiring old system keys: what this node's logs and small objects still have"
            );
        }
        // Nothing was looked at again that could not have changed.
        let looked_ms = work.none.as_ref().map(|none| none.at_ms);
        self.seen.send_replace(Some(Seen {
            request: work.request,
            began_ms: looked_ms.map_or(began_ms, |at| at.min(began_ms)),
            left: left.clone(),
        }));
        work.left = Some(left);
    }

    /// # Errors
    /// Not all nodes seal under a later key.
    async fn pass(&self, work: &mut Work, hosted: &[ShardId]) -> Result<Left, String> {
        let up_to = work.request.up_to.0;
        let epoch = match self.resealer.agreed(up_to).await {
            Ok(epoch) => epoch,
            Err(why) => {
                // One of them may seal under the old key again.
                work.agreed = None;
                return Err(why);
            }
        };
        let log = self.log.as_ref();
        let agreed = *work.agreed.get_or_insert_with(Instant::now);
        if agreed.elapsed() >= self.late {
            // By now this node also knows how far the clocks of the writers are ahead.
            work.since.get_or_insert_with(|| Moment::now(log));
        }
        let mut left = Left::default();
        for shard in hosted.iter().copied() {
            if !self.is_wanted(work.request) {
                return Err(TAKEN_BACK.into());
            }
            // What was sealed before that is in the log by then, or never will be.
            let decided = match work.since {
                Some(since) => all_decided(log, &[shard], since).await,
                None => Ok(false),
            };
            // Another shard's snapshot has taken some of it.
            let has_room = self.finds_room().await;
            let still = log.let_go(shard, up_to, has_room).await;
            match (decided, still) {
                (Ok(true), Ok(still)) if still.is_nothing() => {}
                (Ok(_), Ok(still)) => {
                    if still.in_snapshot && !has_room {
                        let why = "the system disk has no room for a snapshot of a shard";
                        left.why = Some(why.into());
                    }
                    left.shards.push((shard, Some(still)));
                }
                (Err(e), _) | (_, Err(e)) => {
                    left.why = Some(format!("shard {}: {e}", shard.0));
                    left.shards.push((shard, None));
                }
            }
        }
        if left.shards.is_empty() {
            self.small_objects(work, epoch, hosted, &mut left).await?;
        } else {
            work.none = None;
        }
        Ok(left)
    }

    fn is_wanted(&self, request: Retiring) -> bool {
        *self.retiring.borrow() == Some(request)
    }

    async fn finds_room(&self) -> bool {
        let has_room = Arc::clone(&self.has_room);
        let looked = tokio::task::spawn_blocking(move || has_room()).await;
        looked.unwrap_or(false)
    }

    /// A shard whose small objects this node still gets from others, who may have them under the old
    /// key, and how often it was noted that there are such.
    fn on_their_way(&self, hosted: &[ShardId]) -> (Option<ShardId>, u64) {
        let owes = |shard: &&ShardId| self.log.payloads_owed(**shard).is_some();
        let noted = hosted.iter().map(|shard| self.log.payloads_noted(*shard));
        let noted = noted.fold(0, u64::wrapping_add);
        (hosted.iter().find(owes).copied(), noted)
    }

    /// Seals the small objects again that a row names, once all logs are through.
    async fn small_objects(
        &self,
        work: &mut Work,
        epoch: u64,
        hosted: &[ShardId],
        left: &mut Left,
    ) -> Result<(), String> {
        let (from, noted) = self.on_their_way(hosted);
        let is_same = |none: &&NoneLeft| none.of == hosted && none.noted == noted;
        let is_new = |none: &&NoneLeft| none.at.elapsed() < LOOKS_AGAIN;
        let none = work.none.take().filter(|_| from.is_none());
        if let Some(none) = none.as_ref().filter(is_same).filter(is_new) {
            (left.small, left.of_shredded) = (Some(0), none.of_shredded);
            work.none = Some(none.clone());
            return Ok(());
        }
        let at_ms = wall_clock_ms();
        let mut in_the_way = 0;
        if let Some(small) = &self.small {
            let mut after = None;
            loop {
                let (mut old, last) = self.old_ones(small, after, work.request).await?;
                self.seal_all(small, &mut old, work.request, epoch, left)
                    .await?;
                in_the_way += old.len() as u64;
                if last.is_none() {
                    break;
                }
                after = last;
            }
        }
        let (still_from, noted_now) = self.on_their_way(hosted);
        // Those that came during the look can be where it had been already.
        if in_the_way == 0 && (from.or(still_from).is_some() || noted_now != noted) {
            left.why = Some("small objects are still on their way to this node".into());
            in_the_way = 1;
            left.is_guess = true;
        }
        left.small = Some(in_the_way);
        work.none = (in_the_way == 0).then(|| NoneLeft {
            at: Instant::now(),
            at_ms,
            of_shredded: left.of_shredded,
            of: hosted.to_vec(),
            noted,
        });
        Ok(())
    }

    /// The next old ones behind `after`, and where the ones after them begin.
    async fn old_ones(
        &self,
        small: &Arc<SmallObjectStore>,
        mut after: Option<ChunkId>,
        request: Retiring,
    ) -> Result<(HashSet<ChunkId>, Option<ChunkId>), String> {
        let (up_to, at_once) = (request.up_to.0, self.at_once);
        let mut old = HashSet::new();
        loop {
            if !self.is_wanted(request) {
                return Err(TAKEN_BACK.into());
            }
            let began = tokio::time::Instant::now();
            let store = Arc::clone(small);
            let look = move || {
                let mut read = 0;
                let last = store.objects_behind(after, |id, bytes| {
                    read += bytes.len();
                    if may_be_old_object(bytes, up_to) {
                        old.insert(id);
                    }
                    read < PART && old.len() < at_once
                });
                last.map(|last| (old, last)).map_err(|e| e.to_string())
            };
            let looked = tokio::task::spawn_blocking(look).await;
            let last;
            (old, last) = looked.map_err(|e| e.to_string())??;
            if last.is_none() || old.len() >= at_once {
                return Ok((old, last));
            }
            after = last;
            tokio::time::sleep_until(began + PART_TAKES).await;
        }
    }

    /// Seals those of `old` again that a row names, and takes them out. Those that only crypto-shredded
    /// tenants have go out too.
    async fn seal_all(
        &self,
        small: &Arc<SmallObjectStore>,
        old: &mut HashSet<ChunkId>,
        request: Retiring,
        epoch: u64,
        left: &mut Left,
    ) -> Result<(), String> {
        let (mut after, mut why) = (None, None);
        let (mut of_shredded, mut of_others) = (HashSet::new(), HashSet::new());
        while !old.is_empty() {
            let (last, named) = self.named(after, old).await?;
            for (tenant, chunk) in named {
                if !self.is_wanted(request) {
                    return Err(TAKEN_BACK.into());
                }
                if !old.contains(&chunk.chunk_id) {
                    continue;
                }
                match self.seal_again(small, tenant, &chunk, epoch).await {
                    Ok(()) => {
                        old.remove(&chunk.chunk_id);
                        self.sealed_again.inc();
                    }
                    // An object of another tenant may name it too.
                    Err(CannotSeal::Shredded) => {
                        of_shredded.insert(chunk.chunk_id);
                    }
                    Err(CannotSeal::Now(e)) => {
                        of_others.insert(chunk.chunk_id);
                        why = Some(e);
                    }
                }
            }
            let Some(last) = last else {
                break;
            };
            after = Some(last);
        }
        for gone in of_shredded.difference(&of_others) {
            left.of_shredded += u64::from(old.remove(gone));
        }
        if why.is_none() && !old.is_empty() {
            why = Some("no object names it any more".into());
        }
        left.why = why.or(left.why.take());
        Ok(())
    }

    /// What the next objects name of `old`, and where the ones after them begin.
    #[allow(clippy::type_complexity)]
    async fn named(
        &self,
        after: Option<CompositionId>,
        old: &HashSet<ChunkId>,
    ) -> Result<(Option<CompositionId>, Vec<(OrgId, ChunkRef)>), String> {
        let rows = Arc::clone(&self.rows);
        let read = move || {
            let frozen = rows.with_storage_locked(|s| s.freeze())?;
            frozen.rows_after(after, PAGE)
        };
        let read = tokio::task::spawn_blocking(read).await;
        let rows = read.map_err(|e| e.to_string())?;
        let rows = rows.map_err(|e| e.to_string())?;
        let last = rows.last().filter(|_| rows.len() == PAGE);
        let last = last.map(|(row, _)| row.id);
        let of = |row: &Composition| {
            let hot = |i: &usize| matches!(row.location_for(*i), ChunkRefLocation::Hot { .. });
            let named = (0..row.chunks.len()).filter(hot).map(|i| &row.chunks[i]);
            let named = named.filter(|chunk| old.contains(&chunk.chunk_id));
            let named = named.map(|chunk| (row.tenant_id, chunk.clone()));
            named.collect::<Vec<_>>()
        };
        Ok((last, rows.iter().flat_map(|(row, _)| of(row)).collect()))
    }

    async fn seal_again(
        &self,
        small: &Arc<SmallObjectStore>,
        tenant: OrgId,
        chunk: &ChunkRef,
        epoch: u64,
    ) -> Result<(), CannotSeal> {
        let id = chunk.chunk_id;
        let failed = |why: String| CannotSeal::Now(why);
        let read = small.get(&id).map_err(|e| failed(e.to_string()))?;
        let Some(bytes) = read else {
            // Nothing needs it, so it has left.
            return Ok(());
        };
        let old = postcard::from_bytes(&bytes);
        let old: Envelope = old.map_err(|e| failed(e.to_string()))?;
        if old.system_epoch.0 >= epoch {
            return Ok(());
        }
        let new = self.sealing.seal_again(tenant, chunk, &old, epoch).await?;
        let new = postcard::to_stdvec(&new).map_err(|e| failed(e.to_string()))?;
        let small = Arc::clone(small);
        let replaced = tokio::task::spawn_blocking(move || small.replace(&id, &bytes, &new));
        match replaced.await.map_err(|e| failed(e.to_string()))? {
            Ok(true) => Ok(()),
            Ok(false) => Err(failed("somebody has written it meanwhile".into())),
            Err(e) => Err(failed(e.to_string())),
        }
    }

    /// Until there may be something to do again.
    async fn pause(&mut self, work: &Work, hosted: &[ShardId]) {
        let times = 1 << work.in_vain.min(12);
        let is_last = work.left.as_ref().is_some_and(Left::is_nothing);
        // The clients need the disk too.
        let wait = self.between.saturating_mul(times).min(IDLE).max(work.took);
        let now = tokio::time::Instant::now();
        let mut until = now + if is_last { IDLE } else { wait };
        if let Some(agreed) = work.agreed.filter(|_| work.since.is_none()) {
            let is_late = tokio::time::Instant::from(agreed + self.late);
            until = until.min(is_late.max(now + self.between.max(work.took)));
        }
        while tokio::time::Instant::now() < until {
            tokio::select! {
                changed = self.retiring.changed() => {
                    if changed.is_err() {
                        // Nobody is left who could ask for another one.
                        tokio::time::sleep(self.between).await;
                    }
                    return;
                }
                () = tokio::time::sleep(self.between) => {}
            }
            let is_new = |shard: &ShardId| !hosted.contains(shard);
            let get_more = |none: &NoneLeft| self.on_their_way(hosted) != (None, none.noted);
            if (self.hosts)().iter().any(is_new) || work.none.as_ref().is_some_and(get_more) {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests;
