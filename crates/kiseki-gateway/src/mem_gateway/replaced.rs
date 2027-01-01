//! The rows of replaced objects leave, and give up what they reference (ADR-040 §D12).
//!
//! The leader of a row's shard sends the same Delete that a client's delete is. Nothing is freed
//! here: that is for the sweeps of the chunk stores.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use kiseki_chunk::reclaim_fence::Cover;
use kiseki_chunk::ReclaimFence;
use kiseki_common::ids::{CompositionId, NamespaceId, ShardId};
use kiseki_composition::composition::CompositionOps as _;
use kiseki_composition::error::CompositionError;
use kiseki_composition::hydration_signal::Outcome;
use kiseki_composition::persistent::PersistentStoreError;
use kiseki_log::error::LogError;

use super::kept::kept_until_ms;
use super::{composition_error, InMemoryGateway};
use crate::error::GatewayError;
use crate::logged_change::Became;

/// So many Deletes are on their way at once,
const AT_ONCE: usize = 64;
/// and so many chunks go with them, or one object.
const CHUNKS_AT_ONCE: u32 = 10_000;
/// A round looks at so many rows.
const ROWS: usize = 1_000_000;
/// The rows are read in parts of so many.
const PART: usize = 1_000;
/// After so many failures a round leaves the others to the next one.
const FAILURES: usize = 64;

/// One per node.
pub struct ReplacedSweep {
    /// Whose objects these are.
    pub gateway: Arc<InMemoryGateway>,
    /// The shards that this node leads now.
    pub leads: Arc<dyn Fn() -> Vec<ShardId> + Send + Sync>,
    /// Whether there is a retention hold.
    pub fence: Arc<ReclaimFence>,
    /// How long a row stays after this node first saw it.
    pub keep: Duration,
    /// This node's clock, in milliseconds since 1970, if it agrees with those of the others. One
    /// that has leapt must not end six years (ADR-010, T5).
    pub clock: Arc<dyn Fn() -> Option<u64> + Send + Sync>,
    /// How many rows of these shards wait.
    pub waiting: prometheus::IntGauge,
    /// How many have left.
    pub removed: prometheus::IntCounter,
}

/// Since when a node has seen a row while it led its shard.
type Seen = HashMap<CompositionId, Instant>;

impl ReplacedSweep {
    /// Goes on until the process ends.
    pub fn spawn(self) {
        let pause = self.keep / 5;
        let pause = pause.clamp(Duration::from_secs(1), Duration::from_secs(60));
        tokio::spawn(async move {
            let mut seen = Seen::new();
            loop {
                tokio::time::sleep(pause).await;
                if let Err(error) = self.round(&mut seen, Instant::now()).await {
                    tracing::warn!(%error, "replaced objects: a round ended without removing all");
                }
            }
        });
    }

    /// Remove what is due. `seen` goes from one round to the next.
    ///
    /// # Errors
    /// The rows cannot be read, or some could not be removed. Others may have been.
    pub async fn round(&self, seen: &mut Seen, now: Instant) -> Result<u64, GatewayError> {
        let there = self.those_of_led_shards().await?;
        let ended_long_ago = self.those_that_were_kept().await?;
        let since = |id| (id, seen.get(&id).copied().unwrap_or(now));
        *seen = there.into_iter().map(since).collect();
        self.waiting
            .set(i64::try_from(seen.len()).unwrap_or(i64::MAX));
        let due = seen.iter().filter(|(_, since)| now - **since >= self.keep);
        let due = due.map(|(id, _)| (*id, None));
        let kept = ended_long_ago.into_iter().map(|(ms, id)| (id, Some(ms)));
        let due: Vec<_> = due.chain(kept).collect();

        let chunks = tokio::sync::Semaphore::new(CHUNKS_AT_ONCE as usize);
        let (removed, failed) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let last = parking_lot::Mutex::new(None);
        let each = |(id, kept): (CompositionId, Option<u64>)| {
            let (chunks, removed, failed, last) = (&chunks, &removed, &failed, &last);
            async move {
                if failed.load(Ordering::SeqCst) >= FAILURES {
                    return;
                }
                match self.remove(id, chunks).await {
                    Ok(true) => {
                        removed.fetch_add(1, Ordering::SeqCst);
                        self.removed.inc();
                        if kept.is_none() {
                            self.waiting.dec();
                        }
                    }
                    Ok(false) => {}
                    Err(error) => {
                        failed.fetch_add(1, Ordering::SeqCst);
                        *last.lock() = Some(error);
                    }
                }
            }
        };
        let all = futures::stream::iter(due);
        all.for_each_concurrent(AT_ONCE, each).await;
        match last.into_inner() {
            Some(error) => Err(error),
            None => Ok(removed.into_inner() as u64),
        }
    }

    /// The rows that stay for six years, if these are over: of the shards that this node leads, the
    /// ones that are over for longest. Without a clock that can tell there are none.
    async fn those_that_were_kept(&self) -> Result<Vec<(u64, CompositionId)>, GatewayError> {
        let Some(now_ms) = (self.clock)() else {
            return Ok(Vec::new());
        };
        let Some(until) = now_ms.checked_sub(kept_until_ms(0)) else {
            return Ok(Vec::new());
        };
        let store = Arc::clone(&self.gateway.compositions);
        let leads: HashSet<_> = (self.leads)().into_iter().collect();
        let look = move || {
            let (mut there, mut after) = (Vec::new(), None);
            while there.len() < ROWS {
                let part = store.with_storage_locked(|s| s.aside(until, after, PART))?;
                let Some(last) = part.last() else { break };
                after = Some(*last);
                for (ms, id) in part {
                    let owner = store.with_storage_locked(|s| s.owner_of(id))?;
                    match owner {
                        Some(shard) if leads.contains(&shard) => there.push((ms, id)),
                        Some(_) => {}
                        None => store.with_storage_locked(|s| s.not_aside(ms, id))?,
                    }
                }
            }
            Ok::<_, PersistentStoreError>(there)
        };
        let there = tokio::task::spawn_blocking(look).await;
        let there = there.map_err(|e| GatewayError::Upstream(e.to_string()))?;
        there.map_err(|e| composition_error(&e.into()))
    }

    /// The rows that are to leave some time, of the shards that this node leads. Those that stay
    /// for six years are not, and are set aside, whoever leads their shard: no later round reads
    /// them again.
    async fn those_of_led_shards(&self) -> Result<Vec<CompositionId>, GatewayError> {
        let store = Arc::clone(&self.gateway.compositions);
        let leads: HashSet<_> = (self.leads)().into_iter().collect();
        // The tags as of now: one that was acknowledged before counts.
        let deadline = Instant::now() + super::OUTCOME_WAIT;
        self.gateway.await_control_of_now(deadline).await?;
        let mut stays = HashMap::new();
        for ns in self.gateway.compositions.list_namespaces() {
            let keeps = self.gateway.keeps_what_ends(ns.id, ns.tenant_id).await;
            stays.insert(ns.id, keeps);
        }
        let look = move || {
            // Nothing is known of a namespace that is not here, so it may keep versions.
            let mut goes: HashMap<NamespaceId, bool> = HashMap::new();
            let mut goes = |ns| {
                let goes = goes.entry(ns);
                *goes
                    .or_insert_with(|| store.namespace(ns).is_some_and(|ns| !ns.versioning_enabled))
            };
            let (mut there, mut after) = (Vec::new(), None);
            while there.len() < ROWS {
                let part = store.with_storage_locked(|s| s.replaced(after, PART))?;
                let Some(last) = part.last() else { break };
                after = Some(*last);
                let mut aside = Vec::new();
                for id in part {
                    let Some(row) = store.with_storage_locked(|s| s.get(id))? else {
                        continue;
                    };
                    if !goes(row.namespace_id) {
                        continue;
                    }
                    match stays.get(&row.namespace_id) {
                        Some(true) => aside.push(id),
                        Some(false) => {
                            let owner = store.with_storage_locked(|s| s.owner_of(id))?;
                            if owner.is_some_and(|shard| leads.contains(&shard)) {
                                there.push(id);
                            }
                        }
                        // It came after the look at the tags.
                        None => {}
                    }
                }
                if !aside.is_empty() {
                    store.with_storage_locked(|s| s.set_aside(&aside))?;
                }
            }
            Ok::<_, PersistentStoreError>(there)
        };
        let there = tokio::task::spawn_blocking(look).await;
        let there = there.map_err(|e| GatewayError::Upstream(e.to_string()))?;
        there.map_err(|e| composition_error(&e.into()))
    }

    /// `false`: not now.
    async fn remove(
        &self,
        id: CompositionId,
        chunks: &tokio::sync::Semaphore,
    ) -> Result<bool, GatewayError> {
        let row = match self.gateway.compositions.get(id) {
            Ok(row) if row.node.replaced_by.is_some() => row,
            Ok(_) | Err(CompositionError::CompositionNotFound(_)) => return Ok(false),
            Err(e) => return Err(composition_error(&e)),
        };
        // The log would refuse it, and so many of these would leave no round for the others.
        let mark = self
            .gateway
            .compositions
            .log()
            .and_then(|log| log.maintenance());
        if mark.is_some_and(|mark| {
            (self.gateway.shard_of(&row)).is_ok_and(|shard| mark.refuses(shard, row.tenant_id))
        }) {
            return Ok(false);
        }
        let with_it = u32::try_from(row.chunks.len()).unwrap_or(u32::MAX);
        let with_it = chunks.acquire_many(with_it.clamp(1, CHUNKS_AT_ONCE));
        let _until_they_are_given_up = with_it.await;
        // As late as can be: there may have been a hold since the round began.
        if !self.fence.reclaim_allowed(Cover::of([&row.tenant_id])) {
            return Ok(false);
        }
        let Some(log) = self.gateway.compositions.log() else {
            return Ok(false);
        };
        let (tell, _) = tokio::sync::oneshot::channel();
        let sent = self.gateway.sender(&log);
        let deadline = Instant::now() + super::OUTCOME_WAIT;
        // This ends when the references are given up, unlike a client's delete.
        let became = sent.send(self.gateway.delete_of(&row)?, deadline, tell);
        match became.await {
            // By this one, or the tenant's admin was first.
            Ok(Became::Judged(Outcome::Made | Outcome::Refused | Outcome::Outdated)) => Ok(true),
            Ok(Became::Judged(Outcome::Elsewhere) | Became::Moved) => Ok(false),
            Ok(Became::Unknown | Became::RuledOut) => Err(super::outcome_unknown()),
            // Its tenant's key is gone, so its log takes nothing more: the row stays for good
            // (ADR-010, T7). Other rows go on.
            Err(LogError::TenantShredded(_)) => {
                let store = &self.gateway.compositions;
                store
                    .with_storage_locked(|s| s.not_aside(row.node.ended_ms, id))
                    .map_err(|e| composition_error(&e.into()))?;
                Ok(false)
            }
            Err(e) => Err(super::append_error("removal of a replaced object", &e)),
        }
    }
}
