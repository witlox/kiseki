//! What a node says of its own disks when old system keys are retired, and what the leader of the
//! control plane tells the key group about all of them (ADR-003 Rev 3, "The counts").

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use kiseki_chunk::{AsyncChunkOps, SealedUnder};
use kiseki_chunk_cluster::reseal::Sealing;
use kiseki_chunk_cluster::ShardSource;
use kiseki_common::ids::{ChunkId, OrgId, ShardId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_control::iam::wall_clock_ms;
use kiseki_keymanager::keyserver_client::{report_retirement, KeyserverClientConfig, Retiring};
use kiseki_log::old_keys::StillOld;
use kiseki_log::traits::LogOps;
use kiseki_proto::v1::{KnownNode, LastKeyCount, SystemKeyRetirement, SystemKeysLeftResponse};
use tokio::sync::watch;
use tokio::time::Instant;

use super::own_copy::Left;
use super::IDLE;
use crate::cluster_control::current::CATCH_UP_WAIT;
use crate::cluster_control::hold_registry::ControlRaftRegistry;
use crate::cluster_control::key_counts::{Counted, KeyCount, KeyCounts, Verdict};
use crate::cluster_control::{OpenRaftControlStore, ShardStoreApplyHook};

/// A node says the same again if its look is so much later than that of its last word, which gets
/// too old otherwise.
const SAYS_AGAIN_MS: u64 = 6 * 3600 * 1000;

/// What a pass over the node's own copy of its shards found.
#[derive(Clone, Debug)]
pub(crate) struct Seen {
    pub(super) request: Retiring,
    /// When it began to look at the oldest of what it says.
    pub(super) began_ms: u64,
    pub(super) left: Left,
}

/// Where a node's count goes.
#[async_trait]
pub(crate) trait Counts: Send + Sync {
    async fn say(&self, counted: Counted) -> Result<(), String>;
}

#[async_trait]
impl Counts for ControlRaftRegistry {
    async fn say(&self, counted: Counted) -> Result<(), String> {
        let said = self.record_key_count(counted).await;
        said.map_err(|e| e.message().to_owned())
    }
}

/// Of how many shards there are files that are not open here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Closed {
    /// Nobody can say why. They stay.
    pub(super) unexplained: u64,
    /// They come from splits that were given up, or from merges, and are being deleted.
    pub(super) going: u64,
}

/// The files of shards that are not open here.
#[async_trait]
pub(crate) trait Leftovers: Send + Sync {
    /// How many there are. Has those removed that nobody can need.
    async fn look(&self) -> Result<Closed, String>;
}

pub(crate) struct OnThisDisk {
    pub(crate) shards: Arc<kiseki_log::RaftShardStore>,
    pub(crate) control: Arc<OpenRaftControlStore>,
    pub(crate) opener: Arc<ShardStoreApplyHook>,
}

#[async_trait]
impl Leftovers for OnThisDisk {
    async fn look(&self) -> Result<Closed, String> {
        // First: one that is gone is closed before anybody can read that it is.
        let mut gone = self.control.state().given_up_shards().await;
        gone.append(&mut self.control.state().closed_shards().await);
        let found = self.shards.leftovers().map_err(|e| e.to_string())?;
        let mut closed = Closed::default();
        for shard in found.keys() {
            if gone.contains(shard) {
                self.opener.remove_files_of(ShardId(*shard));
                closed.going += 1;
            } else {
                closed.unexplained += 1;
                tracing::warn!(%shard, "retiring old system keys: the disk has files of a shard that is not open here, and nobody can say why");
            }
        }
        Ok(closed)
    }
}

/// After a count a node rests so many times as long as it took.
const RESTS: u32 = 20;

/// Parts of chunks at the last count.
#[derive(Clone, Copy)]
struct LastParts {
    all: u64,
    /// Without those that only crypto-shredded tenants have.
    of_living: u64,
}

/// One per node.
pub(crate) struct Counting {
    /// This node's own.
    pub(crate) chunks: Arc<dyn AsyncChunkOps>,
    pub(crate) log: Arc<dyn LogOps + Send + Sync>,
    pub(crate) sealing: Arc<dyn Sealing>,
    pub(crate) hosts: ShardSource,
    pub(crate) leftovers: Arc<dyn Leftovers>,
    pub(crate) seen: watch::Receiver<Option<Seen>>,
    pub(crate) counts: Arc<dyn Counts>,
    pub(crate) status: Arc<KeyStatus>,
    /// Between two counts while something is left.
    pub(crate) between: Duration,
}

impl Counting {
    pub(crate) fn spawn(mut self) {
        tokio::spawn(async move {
            let mut said: Option<Counted> = None;
            let mut in_vain = 0_u32;
            let mut last = None;
            loop {
                let seen = self.seen.borrow_and_update().clone();
                let Some(seen) = seen else {
                    (said, last) = (None, None);
                    if self.seen.changed().await.is_err() {
                        return;
                    }
                    continue;
                };
                let begin = Instant::now();
                let counted = Counted {
                    retirement: seen.request.id,
                    began_ms: seen.began_ms,
                    found: self.count(&seen, &mut last).await,
                };
                self.status.counts(counted);
                let is_said = said.is_some_and(|before| {
                    (before.retirement, before.found) == (counted.retirement, counted.found)
                        && counted.began_ms < before.began_ms.saturating_add(SAYS_AGAIN_MS)
                });
                in_vain = if is_said { in_vain + 1 } else { 0 };
                if !is_said {
                    match self.counts.say(counted).await {
                        Ok(()) => said = Some(counted),
                        Err(why) => {
                            tracing::warn!(why, "retiring old system keys: the control plane did not take this node's count");
                        }
                    }
                }
                // It goes through all records, and the clients need the node too.
                let rest = self.between.max(begin.elapsed() * RESTS);
                let wait = self.between.saturating_mul(1 << in_vain.min(12));
                let wait = wait.min(IDLE).max(rest);
                tokio::select! {
                    changed = self.seen.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        // The other worker can have found something new at each of its passes.
                        tokio::time::sleep(rest).await;
                    }
                    () = tokio::time::sleep(wait) => {}
                }
            }
        });
    }

    async fn count(&self, seen: &Seen, last: &mut Option<LastParts>) -> KeyCount {
        let left = &seen.left;
        let has = |still: &Option<StillOld>| still.is_some_and(|still| still.is_something());
        let mut found = KeyCount {
            logs: left.shards.iter().filter(|(_, still)| has(still)).count() as u64,
            small: left.small.filter(|_| !left.is_guess).unwrap_or(0),
            of_shredded: left.of_shredded,
            // A log that could not be asked or has not decided yet, or a pass that did not come to
            // the small objects.
            failed: left.shards.iter().any(|(_, still)| !has(still))
                || (left.shards.is_empty() && left.small.is_none())
                || left.is_guess,
            ..KeyCount::default()
        };
        match self.leftovers.look().await {
            Ok(closed) => {
                found.leftovers = closed.unexplained;
                found.failed |= closed.going > 0;
            }
            Err(why) => {
                tracing::warn!(why, "retiring old system keys: the files of closed shards");
                found.failed = true;
            }
        }
        match self.chunks.sealed_under(seen.request.up_to.0).await {
            Ok(under) => self.count_chunks(&under, &mut found, last).await,
            Err(e) => {
                tracing::warn!(error = %e, "retiring old system keys: the chunk store");
                found.failed = true;
            }
        }
        found
    }

    async fn count_chunks(
        &self,
        under: &SealedUnder,
        found: &mut KeyCount,
        last: &mut Option<LastParts>,
    ) {
        found.of_slabs = under.of_slabs;
        found.parts = under.parts.values().sum();
        let all = found.parts;
        // Whose they are takes a look at all rows, so it comes last: while they get fewer, others
        // are still being sealed again.
        let is_last = last.is_some_and(|last| last.all == all || last.of_living == 0);
        let is_rest = !(KeyCount { parts: 0, ..*found }).is_something();
        if all > 0 && is_last && is_rest {
            self.take_out_shredded(under, found).await;
        }
        *last = Some(LastParts {
            all,
            of_living: found.parts,
        });
    }

    async fn take_out_shredded(&self, under: &SealedUnder, found: &mut KeyCount) {
        match self.of_shredded(&under.parts).await {
            Ok(chunks) => {
                let parts: u64 = chunks.iter().map(|chunk| under.parts[chunk]).sum();
                found.parts -= parts;
                found.of_shredded += parts;
            }
            Err(why) => tracing::warn!(why, "retiring old system keys: whose chunks these are"),
        }
    }

    /// Those of `parts` that only shredded tenants have a row of.
    async fn of_shredded(&self, parts: &HashMap<ChunkId, u64>) -> Result<HashSet<ChunkId>, String> {
        let mut tenants: HashMap<OrgId, bool> = HashMap::new();
        let (mut gone, mut living) = (HashSet::new(), HashSet::new());
        for shard in (self.hosts)() {
            let rows = self.log.cluster_chunk_state_iter(shard).await;
            for (tenant, chunk, _) in rows.map_err(|e| e.to_string())? {
                if !parts.contains_key(&chunk) {
                    continue;
                }
                let is_shredded = if let Some(known) = tenants.get(&tenant) {
                    *known
                } else {
                    let is = self.sealing.is_shredded(tenant).await;
                    tenants.insert(tenant, is);
                    is
                };
                let of = if is_shredded { &mut gone } else { &mut living };
                of.insert(chunk);
            }
        }
        gone.retain(|chunk| !living.contains(chunk));
        Ok(gone)
    }
}

/// What the leader of the control plane finds, for whoever may destroy the keys.
#[async_trait]
pub(crate) trait KeyGroup: Send + Sync {
    async fn hears(&self, retirement: uuid::Uuid, has_nothing: bool) -> Result<(), String>;
}

#[async_trait]
impl KeyGroup for KeyserverClientConfig {
    async fn hears(&self, retirement: uuid::Uuid, has_nothing: bool) -> Result<(), String> {
        report_retirement(self, retirement, has_nothing).await
    }
}

/// The only one in the counts of [`KeyStatus`].
const THIS: kiseki_common::ids::NodeId = kiseki_common::ids::NodeId(0);

/// What the cluster has under the retired keys, by the counts of its nodes.
///
/// # Errors
/// This node does not know the state of the control plane, or which nodes there are.
pub(crate) async fn verdict(
    control: &OpenRaftControlStore,
    sealing: &dyn Sealing,
    retirement: uuid::Uuid,
) -> Result<Verdict, String> {
    let current = control.catch_up(CATCH_UP_WAIT).await;
    current.map_err(|e| e.to_string())?;
    let nodes = sealing.nodes().await?;
    let counts = control.state().key_counts().await;
    Ok(counts.verdict(retirement, nodes, wall_clock_ms()))
}

/// What this node found itself, and when it said so.
type Own = (KeyCounts, Option<std::time::Instant>);

/// For `kiseki-admin keys status`, and for a keyserver that is to destroy the keys.
#[derive(Default)]
pub(crate) struct KeyStatus {
    /// Since it was started.
    own: std::sync::Mutex<Own>,
    /// What the key group said last of the retirement that goes on.
    pub(crate) said: arc_swap::ArcSwapOption<SystemKeyRetirement>,
    /// When, by this node's clock.
    pub(crate) heard_ms: std::sync::atomic::AtomicU64,
    /// Not on a server alone.
    pub(crate) cluster: std::sync::OnceLock<(Arc<OpenRaftControlStore>, Arc<dyn Sealing>)>,
}

impl KeyStatus {
    fn counts(&self, counted: Counted) {
        let (own, at) = &mut *self.own.lock().lock_or_die("reseal.own_count");
        let is_taken = own.record(THIS, counted, wall_clock_ms()).is_ok();
        if is_taken && own.of(THIS.0) == Some(&counted) {
            *at = Some(std::time::Instant::now());
        }
    }

    /// The last count for `retirement` that said yes or no.
    fn last_count(&self, retirement: uuid::Uuid) -> Option<LastKeyCount> {
        let own = self.own.lock().lock_or_die("reseal.own_count");
        let counted = own.0.of(THIS.0).filter(|c| c.retirement == retirement)?;
        let found = counted.found;
        if !found.is_nothing() && !found.is_something() {
            return None;
        }
        // A clock that was put back makes nothing younger.
        let since = u64::try_from(own.1?.elapsed().as_millis()).unwrap_or(u64::MAX);
        Some(LastKeyCount {
            has_nothing: found.is_nothing(),
            age_ms: wall_clock_ms().saturating_sub(counted.began_ms).max(since),
        })
    }

    /// What node `me` tells a keyserver, which is to destroy the keys of `retirement` (ADR-003).
    /// `at`: where the management services of others are.
    ///
    /// # Errors
    /// It does not know which nodes there are.
    pub(crate) async fn left(
        &self,
        retirement: uuid::Uuid,
        me: u64,
        at: &[(u64, String)],
    ) -> Result<SystemKeysLeftResponse, String> {
        let cluster = self.cluster.get();
        let (control, sealing) = cluster.ok_or("this node has no control plane")?;
        let current = control.catch_up(CATCH_UP_WAIT).await;
        current.map_err(|e| e.to_string())?;
        let nodes = sealing.nodes().await?;
        let addr_of = |node| at.iter().filter(move |(id, _)| *id == node);
        let named = nodes.into_iter().map(|node| KnownNode {
            node_id: node,
            addr: addr_of(node)
                .map(|(_, at)| at.clone())
                .next()
                .unwrap_or_default(),
        });
        Ok(SystemKeysLeftResponse {
            node_id: me,
            nodes: named.collect(),
            last_count: self.last_count(retirement),
        })
    }

    /// `null` if nothing is being retired.
    pub(crate) async fn json(&self) -> serde_json::Value {
        let Some(said) = self.said.load_full() else {
            return serde_json::Value::Null;
        };
        let id = uuid::Uuid::from_slice(&said.id).unwrap_or_default();
        let mut all = serde_json::json!({
            "id": id, "up_to": said.up_to, "by": said.by, "reason": said.reason,
            "asked_at_ms": said.at_ms, "quiet_since_ms": said.quiet_since_ms,
            "quiet_last_ms": said.quiet_last_ms, "quiet_ms": said.quiet_ms,
            "heard_at_ms": self.heard_ms.load(std::sync::atomic::Ordering::Relaxed), "keep_ms": said.keep_ms, "through": said.through,
        });
        let Some((control, sealing)) = self.cluster.get() else {
            all["why"] = "a server alone keeps its log for ever, and the old keys with it".into();
            return all;
        };
        match verdict(control, sealing.as_ref(), id).await {
            Ok(verdict) => {
                all["waits_for_words_only"] = verdict.waits_for_words_only().into();
                all["nodes"] = nodes_of(&verdict);
            }
            Err(why) => all["why"] = why.into(),
        }
        all
    }
}

fn nodes_of(verdict: &Verdict) -> serde_json::Value {
    let node = |node: &u64, state: &str| serde_json::json!({"node_id": node, "state": state});
    let done = verdict.done.iter().map(|n| node(n, "nothing left"));
    let unknown = verdict.failed.iter().map(|n| node(n, "not known"));
    let left = verdict.left.iter().map(|(n, found)| {
        let mut all = node(n, "has some");
        all["chunk_parts"] = found.parts.into();
        all["slab_parts"] = found.of_slabs.into();
        all["small_objects"] = found.small.into();
        all["logs"] = found.logs.into();
        all["closed_shards"] = found.leftovers.into();
        all["not_all_known"] = found.failed.into();
        all
    });
    done.chain(unknown).chain(left).collect()
}

/// One per node. Does something on the leader of the control plane only.
pub(crate) struct Deciding {
    pub(crate) control: Arc<OpenRaftControlStore>,
    pub(crate) node: u64,
    pub(crate) sealing: Arc<dyn Sealing>,
    pub(crate) retiring: watch::Receiver<Option<Retiring>>,
    pub(crate) group: Arc<dyn KeyGroup>,
    /// Between two looks.
    pub(crate) between: Duration,
}

impl Deciding {
    pub(crate) fn spawn(mut self) {
        tokio::spawn(async move {
            let mut said: Option<(uuid::Uuid, bool, Instant)> = None;
            loop {
                let request = *self.retiring.borrow_and_update();
                let leader = self.control.raft().current_leader().await;
                let request = request.filter(|_| leader == Some(self.node));
                said = match request {
                    Some(request) => self.look(request, said).await,
                    None => None,
                };
                tokio::select! {
                    changed = self.retiring.changed() => {
                        if changed.is_err() {
                            return;
                        }
                    }
                    () = tokio::time::sleep(self.between) => {}
                }
            }
        });
    }

    /// What was said last, and when.
    async fn look(
        &self,
        request: Retiring,
        said: Option<(uuid::Uuid, bool, Instant)>,
    ) -> Option<(uuid::Uuid, bool, Instant)> {
        let found = verdict(&self.control, self.sealing.as_ref(), request.id).await;
        let word = match &found {
            // It can have been taken back meanwhile.
            Ok(verdict) => verdict.word(*self.retiring.borrow() != Some(request)),
            Err(why) => {
                tracing::warn!(why, "retiring old system keys: the counts of the nodes");
                None
            }
        };
        // The key group's time stands still while it hears nothing.
        let Some(is_ready) = word else {
            return said;
        };
        let is_new = |(id, was_ready, at): (uuid::Uuid, bool, Instant)| {
            (id, was_ready) != (request.id, is_ready) || at.elapsed() >= IDLE
        };
        if !said.is_none_or(is_new) {
            return said;
        }
        match self.group.hears(request.id, is_ready).await {
            Ok(()) => {
                tracing::info!(id = %request.id, is_ready, verdict = ?found, "retiring old system keys: what the nodes still have");
                Some((request.id, is_ready, Instant::now()))
            }
            Err(why) => {
                tracing::warn!(
                    why,
                    "retiring old system keys: the keyservers did not hear what the nodes have"
                );
                None
            }
        }
    }
}

#[cfg(test)]
mod tests;
