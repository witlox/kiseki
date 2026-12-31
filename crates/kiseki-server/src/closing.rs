//! Merged shards are closed once no node needs their logs (ADR-034 §2b).
//!
//! Every node knows for itself whether it still needs the log of a merged shard. The one that
//! leads the control plane asks them all, and closes the shard if none does. What each node does
//! then is the apply hook's.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kiseki_audit::{audit_text, AuditText};
use kiseki_common::ids::{NodeId, ShardId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_composition::composition::CompositionStore;
use kiseki_log::counts::ClosedShard;
use kiseki_log::{LogOps, RaftShardStore};
use kiseki_proto::v1 as pb;
use prometheus::{IntCounter, IntGauge, Registry};

use crate::cluster_control::hold_registry::ControlRaftRegistry;
use crate::cluster_control::merges::MergedShard;
use crate::cluster_control::state_machine::ShardOwner;
use crate::cluster_control::{ControlCommand, ControlResponse, OpenRaftControlStore};

/// How often the leader of the control plane asks.
const EVERY: Duration = Duration::from_secs(60);

const DAY: Duration = Duration::from_secs(24 * 3600);

/// So long an answer of another node may take.
const ANSWER_WITHIN: Duration = Duration::from_secs(3);

/// What this node has of merged shards.
#[derive(Clone)]
pub(crate) struct Here {
    pub(crate) store: Arc<RaftShardStore>,
    pub(crate) control: Arc<OpenRaftControlStore>,
    pub(crate) compositions: Arc<CompositionStore>,
}

impl Here {
    /// Whether this node needs the log of the merged `shard` no more.
    ///
    /// # Errors
    /// Why it does, or cannot tell.
    pub(crate) async fn lets_go_of(&self, shard: ShardId) -> Result<(), String> {
        let state = self.control.state();
        let ShardOwner::Merged(into) = state.split_owner(shard).await else {
            return Err("the merge is not in the map here".into());
        };
        let log = |e: kiseki_log::error::LogError| e.to_string();
        // Its own merge is over, so all that it had to say about who has what is applied here.
        let own = self.store.splits(shard).await.map_err(log)?;
        let counts = self.store.counts(shard).await.map_err(log)?;
        if own.begun().is_some() || counts.gone_to() != Some(into) {
            return Err("its merge is not over in its log".into());
        }
        if !self.store.has_counts_of(into, shard).await {
            return Err("the other shard does not have all its counts".into());
        }
        if self.store.lowest_pin(shard).await.map_err(log)?.is_some() {
            return Err("somebody reads by a pin".into());
        }
        // Afterwards such a shard could not see any more that this one has its counts.
        for lower in state.merged_into(shard).await {
            let counts = self.store.counts(lower).await.map_err(log)?;
            if counts.gone_to().is_none() {
                return Err(format!(
                    "the merge of shard {} into it is not over",
                    lower.0
                ));
            }
        }
        if self.store.payloads_owed(shard).is_some() {
            return Err("bytes of small objects are missing".into());
        }
        let through = self.compositions.has_given_all(shard);
        if !through.map_err(|e| e.to_string())? {
            return Err("the other shard has not taken its rows".into());
        }
        // Its log has the entries about the namespace.
        let namespaces = self.compositions.list_namespaces();
        if namespaces.iter().any(|ns| ns.shard_id == shard) {
            return Err("it is the own shard of a namespace".into());
        }
        Ok(())
    }

    /// What answers in place of `shard`. Only for one that this node lets go of.
    async fn left_of(&self, shard: ShardId) -> Result<ClosedShard, String> {
        let log = self.store.splits(shard).await.map_err(|e| e.to_string())?;
        let tenant = self.store.shard_tenant(shard);
        Ok(ClosedShard {
            tenant: tenant.ok_or("whose the shard is cannot be read now")?,
            gave_to: log.children().iter().map(|part| part.shard).collect(),
        })
    }
}

/// What is told of it.
#[derive(Clone)]
pub(crate) struct Gauges {
    closed: IntCounter,
    waiting: IntGauge,
}

impl Gauges {
    /// # Errors
    /// A name is taken.
    pub(crate) fn register(registry: &Registry) -> Result<Self, prometheus::Error> {
        let closed = IntCounter::new(
            "kiseki_merged_shards_closed_total",
            "Merged shards that this node has closed as leader of the control plane.",
        )?;
        let waiting = IntGauge::new(
            "kiseki_merged_shards_open",
            "Shards that were merged into another one and whose logs some node still needs, or may need. Only the leader of the control plane says it.",
        )?;
        registry.register(Box::new(closed.clone()))?;
        registry.register(Box::new(waiting.clone()))?;
        Ok(Self { closed, waiting })
    }
}

/// What another node says.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Says {
    Yes,
    No(String),
    /// Nothing. Or it does not know the question.
    Nothing(String),
}

/// Closes merged shards.
pub(crate) struct Closing {
    pub(crate) here: Here,
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) audit: Arc<dyn kiseki_audit::AuditOps + Send + Sync>,
    pub(crate) node_id: u64,
    pub(crate) gauges: Gauges,
    /// By how much it is faster, for the scenarios.
    pub(crate) faster: u32,
    pub(crate) waits: Waits,
}

/// Since when a merged shard could not be closed, and when that was said last. It holds back every
/// merge that would begin by itself.
#[derive(Default)]
pub(crate) struct Waits(Mutex<HashMap<ShardId, (Instant, Option<Instant>)>>);

impl Waits {
    /// Whether to say of `shard` that it is still open: once in `every`, if it has been for as long.
    fn is_to_tell(&self, shard: ShardId, every: Duration, now: Instant) -> bool {
        let mut waits = self.0.lock().lock_or_die("closing.waits");
        let (since, told) = waits.entry(shard).or_insert((now, None));
        let is_to_tell = now.duration_since(told.unwrap_or(*since)) >= every;
        if is_to_tell {
            *told = Some(now);
        }
        is_to_tell
    }

    fn keep(&self, open: impl Fn(&ShardId) -> bool) {
        let mut waits = self.0.lock().lock_or_die("closing.waits");
        waits.retain(|shard, _| open(shard));
    }
}

impl Closing {
    /// Runs until the process ends.
    pub(crate) async fn run(self) {
        loop {
            tokio::time::sleep(EVERY / self.faster.max(1)).await;
            self.look().await;
        }
    }

    /// Close the merged shards that no node needs. Only the leader of the control plane does.
    async fn look(&self) {
        if self.registry.leads().await.is_err() {
            self.gauges.waiting.set(0);
            self.waits.keep(|_| false);
            return;
        }
        let state = self.here.control.state();
        let mut open = 0;
        let all = state.merged_shards().await;
        self.waits
            .keep(|shard| all.iter().any(|m| m.record.shard_id == *shard));
        for merged in all {
            match self.try_to_close(&merged).await {
                Ok(()) => self.gauges.closed.inc(),
                Err(why) => {
                    open += 1;
                    let shard = merged.record.shard_id;
                    let every = DAY / self.faster.max(1);
                    if self.waits.is_to_tell(shard, every, Instant::now()) {
                        tracing::warn!(shard = %shard.0, why, "a shard that was merged long ago is still open, and no merge begins by itself meanwhile");
                    } else {
                        tracing::debug!(shard = %shard.0, why, "a merged shard is not closed yet");
                    }
                }
            }
        }
        self.gauges.waiting.set(open);
    }

    async fn try_to_close(&self, merged: &MergedShard) -> Result<(), String> {
        let shard = merged.record.shard_id;
        self.here.lets_go_of(shard).await?;
        let left = self.here.left_of(shard).await?;
        for (node, says) in self.ask(shard).await {
            match says {
                Says::Yes => {}
                Says::No(why) | Says::Nothing(why) => return Err(format!("node {node}: {why}")),
            }
        }
        let what = audit_text!["shard ", shard, ", merged into ", merged.into, ": closed"];
        self.record(what.clone()).await.map_err(|e| e.to_string())?;
        let shard_id = shard;
        let done = self
            .here
            .control
            .submit(ControlCommand::CloseMerged { shard_id, left })
            .await;
        let (why, ends) = match done {
            Ok(ControlResponse::Applied) => {
                tracing::info!(shard_id = %shard.0, into = %merged.into.0, "a merged shard is closed: no node needs its log");
                return Ok(());
            }
            Ok(refused) => (format!("{refused:?}"), ": refused by the control plane"),
            Err(e) => (e.to_string(), ": not confirmed"),
        };
        if let Err(e) = self.record(audit_text![what, ends]).await {
            tracing::warn!(error = %e, "that a merged shard was not closed after all is not on record");
        }
        Err(why)
    }

    /// Ask all other nodes that are not evicted, and whoever else has the shard.
    async fn ask(&self, shard: ShardId) -> Vec<(u64, Says)> {
        let control = &self.here.control;
        let mut nodes: BTreeSet<u64> = self.registry.other_nodes().collect();
        nodes.extend(control.voters().into_iter().map(|(id, _)| id));
        if let Some(view) = self.here.store.membership_view(shard) {
            nodes.extend(view.voters.iter().chain(&view.learners));
        }
        let evicted = control.state().evicted_nodes().await;
        nodes.retain(|n| *n != self.node_id && !evicted.contains(&NodeId(*n)));
        let asked = nodes.into_iter().map(|node| async move {
            let says = tokio::time::timeout(ANSWER_WITHIN, self.ask_one(node, shard));
            let silent = |_| Says::Nothing("it does not answer".into());
            (node, says.await.unwrap_or_else(silent))
        });
        futures::future::join_all(asked).await
    }

    async fn ask_one(&self, node: u64, shard: ShardId) -> Says {
        let ask = pb::LetsGoOfRequest {
            shard_id: shard.0.as_bytes().to_vec(),
        };
        let says = match self.registry.connect(node).await {
            Ok(mut there) => there.lets_go_of(ask).await,
            Err(e) => Err(e),
        };
        match says.map(tonic::Response::into_inner) {
            Ok(says) if says.yes => Says::Yes,
            Ok(says) => Says::No(says.because),
            Err(e) => Says::Nothing(e.message().to_owned()),
        }
    }

    async fn record(&self, what: AuditText) -> Result<(), kiseki_audit::error::AuditError> {
        let event = crate::drain_driver::node_lifecycle_event(self.node_id, "control-plane", what);
        self.audit.append_committed(event).await
    }
}

#[cfg(test)]
mod tests;
