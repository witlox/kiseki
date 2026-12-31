//! A delete, a removal or a rename on its way through the log.
//!
//! Every node's hydrator applies it, and says what it removed. The node that
//! sent it gives up the references that went with that (I-C2). If it did that
//! within the request, a client that goes away, or a hydrator that is slow,
//! would leave them counted for good.

use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_chunk::AsyncChunkOps;
use kiseki_common::ids::{ChunkId, CompositionId, OrgId, SequenceNumber, ShardId};
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::hydration_signal::{Judged, Outcome, Removed};
use kiseki_composition::{log_bridge, CompositionError};
use kiseki_log::counts::who_counts;
use kiseki_log::delta::OperationType;
use kiseki_log::error::LogError;
use kiseki_log::intent::PerspectiveSeq;
use kiseki_log::leases::{LeaseProof, TakenBefore};
use kiseki_log::traits::{AppendForwarder, LogOps, Placed};

pub(crate) type SharedLog = Arc<dyn LogOps + Send + Sync>;

/// How long the sender waits for this node to apply a change, beyond the
/// request's own time.
const APPLIED_LATE: Duration = Duration::from_secs(600);

/// How many references may wait on this node for merges to end: some 32 MB.
static WAITING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1_000_000);

/// The pause before the log is asked again who counts.
const ASK_WHO_COUNTS: Duration = Duration::from_millis(200);

/// What became of a change that was sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Became {
    /// This node has applied it.
    Judged(Outcome),
    /// It may be in the log.
    Unknown,
    /// No log has it: the key is another shard's.
    Moved,
    /// No log has it, and none ever will under the sequence that it had. After
    /// this node's store came from another one, a log can have had it; then
    /// the rows tell.
    RuledOut,
}

impl From<Option<Outcome>> for Became {
    fn from(outcome: Option<Outcome>) -> Self {
        outcome.map_or(Self::Unknown, Self::Judged)
    }
}

pub(crate) struct LoggedChange {
    pub shard: ShardId,
    pub tenant_id: OrgId,
    pub operation: OperationType,
    pub hashed_key: [u8; 32],
    pub payload: Vec<u8>,
    /// The id of a named change. Else its place in the log is what it is
    /// judged by.
    pub named: Option<uuid::Uuid>,
    /// For a change that can be sent again: what all its sends are sent as.
    pub once: Option<PerspectiveSeq>,
    /// The object that reads wait for, because it is about to go.
    pub deletes: Option<CompositionId>,
    /// The leases that it is made under. Only with `once`.
    pub under: Vec<LeaseProof>,
}

pub(crate) struct ChangeSender {
    pub log: SharedLog,
    pub forwarder: Option<Arc<dyn AppendForwarder>>,
    pub compositions: Arc<CompositionStore>,
    pub chunks: Arc<dyn AsyncChunkOps>,
}

impl ChangeSender {
    /// Returns what became of the change, once this node has applied it and the
    /// references are given up. `None`: that is not known. An error: the log
    /// may not have it. `tell` hears it before the references go: an object can
    /// have thousands, and each is an entry of its own.
    pub async fn send(
        self,
        change: LoggedChange,
        deadline: Instant,
        tell: tokio::sync::oneshot::Sender<Became>,
    ) -> Result<Became, LogError> {
        let (shard, tenant_id) = (change.shard, change.tenant_id);
        // #111: forward-aware, so that the leader commits it wherever it is.
        let append = log_bridge::build_chunk_and_delta_request(
            shard,
            tenant_id,
            change.operation,
            change.hashed_key,
            Vec::new(),
            change.payload,
            Vec::new(),
        );
        let (log, forwarder) = (self.log.as_ref(), self.forwarder.as_deref());
        let placed = match change.once {
            Some(seq) => {
                let under = &change.under;
                log_bridge::append_once_forwarding_to(log, forwarder, &append, seq, under).await
            }
            None => {
                (log_bridge::append_forwarding_to(log, forwarder, &append).await).map(Placed::In)
            }
        };
        let (seq, ruled_out) = match placed {
            Ok(Placed::In(seq)) => (seq, false),
            Ok(Placed::RuledOut(seq)) => (seq, true),
            Err(LogError::KeyOutOfRange(_)) => return Ok(Became::Moved),
            // The log looked, and does not have it.
            Err(
                e @ LogError::LeaseFenced {
                    taken_before: TakenBefore::No,
                    ..
                },
            ) => return Err(e),
            Err(e) => {
                if let Some(id) = change.named {
                    tokio::spawn(self.release_late(shard, tenant_id, Judged::Change(id)));
                }
                return Err(e);
            }
        };
        if let Some(id) = change.deletes {
            match self.compositions.mark_deleted(id, shard, seq) {
                Ok(()) | Err(CompositionError::CompositionNotFound(_)) => {}
                Err(e) => tracing::warn!(error = %e, "gateway delete: reads do not wait for it"),
            }
        }
        if !self.applied(shard, seq, deadline).await {
            if change.deletes.is_some() {
                tracing::error!(shard = %shard.0, seq = seq.0, "gateway delete: never applied here — I-C2 refcount leak, if it removed something");
            }
            return Ok(Became::Unknown);
        }
        let judged = change
            .named
            .map_or(Judged::Entry(shard, seq), Judged::Change);
        let hydration = self.compositions.hydration();
        let (outcome, removed) = (hydration.outcome(judged), hydration.take_removed(judged));
        if ruled_out && outcome.is_none() {
            return Ok(Became::RuledOut);
        }
        // Nobody may be waiting any more.
        let _ = tell.send(outcome.into());
        // What this entry removed, and not what the request saw: something else
        // may have the name by then, or another delete was first.
        // Two sends of one named change share its id: then one of them finds it.
        let expected = change.named.is_none() && outcome == Some(Outcome::Made);
        match removed {
            Some(removed) => self.release(tenant_id, &removed).await,
            // This node's base came from another one, or the change was judged
            // too long ago.
            None if change.deletes.is_some() && (outcome.is_none() || expected) => {
                tracing::error!(shard = %shard.0, seq = seq.0, "gateway delete: what it removed is not known — I-C2 refcount leak, if it removed something");
            }
            None => {}
        }
        Ok(outcome.into())
    }

    /// The log can have a change although its append failed. If this node
    /// applies it, give up the references of what it removed.
    async fn release_late(self, shard: ShardId, tenant_id: OrgId, by: Judged) {
        let until = Instant::now() + APPLIED_LATE;
        let hydration = self.compositions.hydration();
        let judged = || hydration.outcome(by).is_some();
        if !hydration.wait_quietly(until, judged).await {
            return;
        }
        // It is said before the batch is stored, and again if that fails.
        while Instant::now() < until {
            if let Ok(tip) = self.log.read_barrier(shard).await {
                if self.applied(shard, tip, until).await {
                    if let Some(removed) = hydration.take_removed(by) {
                        self.release(tenant_id, &removed).await;
                    }
                    return;
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        tracing::error!(shard = %shard.0, "gateway: a change without an answer is not applied here — I-C2 refcount leak, if it removed something");
    }

    async fn applied(&self, shard: ShardId, seq: SequenceNumber, deadline: Instant) -> bool {
        let applied = || self.compositions.applied(shard).is_ok_and(|at| at >= seq);
        if (self.compositions.hydration())
            .wait_until(deadline, applied)
            .await
        {
            return true;
        }
        (self.compositions.hydration())
            .wait_quietly(Instant::now() + APPLIED_LATE, applied)
            .await
    }

    /// Give up the references of what was removed, on the shard that counts
    /// them. What no shard references any more, each node frees by itself
    /// (`kiseki_chunk_cluster::reclaim`): neither one shard's count nor this
    /// node's says that a chunk is unused.
    async fn release(&self, tenant_id: OrgId, removed: &Removed) {
        if !self.log.counts_chunk_references() {
            for chunk_id in &removed.chunks {
                let _ = self.chunks.decrement_refcount(chunk_id).await;
            }
            return;
        }
        let counted_in = removed.counted_in;
        let counts = who_counts(self.log.as_ref(), counted_in).await;
        let given_up = GivenUp {
            log: Arc::clone(&self.log),
            forwarder: self.forwarder.clone(),
            tenant_id,
            // Its leader says that there is none.
            shard: counts.unwrap_or(counted_in),
        };
        let left = given_up.each_of(removed.chunks.clone()).await;
        if !left.is_empty() {
            given_up.once_they_are_there(left);
        }
    }
}

/// References of `tenant_id` that `shard` is told to give up.
struct GivenUp {
    log: SharedLog,
    forwarder: Option<Arc<dyn AppendForwarder>>,
    tenant_id: OrgId,
    shard: ShardId,
}

impl GivenUp {
    /// Give up one reference of each chunk. Returns those that the shard refused, because it
    /// does not count any more: then nothing was given up of them.
    async fn each_of(&self, chunks: Vec<ChunkId>) -> Vec<ChunkId> {
        let mut chunks = chunks.into_iter();
        while let Some(chunk_id) = chunks.next() {
            if !self.is_given_up(chunk_id).await {
                return std::iter::once(chunk_id).chain(chunks).collect();
            }
        }
        Vec::new()
    }

    /// The shard is being merged into another one, or was: that one gives them up, as soon as
    /// it has all counts (ADR-034 §2b). Nobody waits for it.
    fn once_they_are_there(mut self, mut chunks: Vec<ChunkId>) {
        let many = u32::try_from(chunks.len()).unwrap_or(u32::MAX);
        let Ok(place) = WAITING.try_acquire_many(many) else {
            tracing::error!(shard = %self.shard.0, chunks = many, "gateway delete: too many references wait for a merge — I-C2 refcount leak");
            return;
        };
        tokio::spawn(async move {
            let _place = place;
            while !chunks.is_empty() {
                // Not before this node has it from the log: then the other shard has the rows.
                match self.log.counts_went_to(self.shard).await {
                    Ok(Some(to)) => {
                        self.shard = to;
                        chunks = self.each_of(chunks).await;
                    }
                    Ok(None) => tokio::time::sleep(ASK_WHO_COUNTS).await,
                    Err(e) => {
                        tracing::error!(shard = %self.shard.0, error = %e, chunks = chunks.len(), "gateway delete: who counts these references is not known here — I-C2 refcount leak");
                        return;
                    }
                }
            }
        });
    }

    /// I-C2 (#111, delete half): commit the decrement of one released
    /// reference, at the shard's leader. `false` only if the shard refused,
    /// because its counts are elsewhere.
    ///
    /// The decrement is a Raft `client_write` — it can ONLY commit on
    /// the shard leader. When the DELETE lands on a follower, the typed
    /// `ForwardToLeader` hint is re-issued via the #111 forwarder, exactly
    /// like the Delete delta emit. What fails otherwise (no forwarder wired,
    /// an election on both hops) may have been committed, so it is not tried
    /// again, and is logged at ERROR: a dropped decrement is a leak until an
    /// operator's audit, so it must never be quiet.
    async fn is_given_up(&self, chunk_id: ChunkId) -> bool {
        let (shard, tenant) = (self.shard, self.tenant_id);
        let mut given_up = self
            .log
            .decrement_chunk_refcount(shard, tenant, chunk_id)
            .await;
        if let Err(LogError::ForwardToLeader { leader_node_id, .. }) = given_up {
            let Some(fwd) = self.forwarder.as_deref() else {
                tracing::error!(
                    leader = leader_node_id.0,
                    chunk_id = %chunk_id,
                    "gateway delete: cluster refcount decrement needs the shard \
                     leader but no append-forwarder is wired — I-C2 refcount leak",
                );
                return true;
            };
            given_up = fwd
                .forward_decrement_chunk_refcount(leader_node_id, shard, tenant, chunk_id)
                .await;
        }
        match given_up {
            Ok(_) => true,
            Err(LogError::CountsElsewhere(_)) => false,
            Err(e) => {
                tracing::error!(
                    error = %e,
                    chunk_id = %chunk_id,
                    "gateway delete: cluster refcount decrement FAILED — I-C2 \
                     refcount leak (chunk will never tombstone without operator \
                     action)",
                );
                true
            }
        }
    }
}
