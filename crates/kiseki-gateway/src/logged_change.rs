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
use kiseki_log::delta::OperationType;
use kiseki_log::error::LogError;
use kiseki_log::intent::PerspectiveSeq;
use kiseki_log::leases::{LeaseProof, TakenBefore};
use kiseki_log::traits::{AppendForwarder, LogOps, Placed};

pub(crate) type SharedLog = Arc<dyn LogOps + Send + Sync>;

/// How long the sender waits for this node to apply a change, beyond the
/// request's own time.
const APPLIED_LATE: Duration = Duration::from_secs(600);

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

    /// Give up the references of what was removed, on the shard that counted
    /// them. What no shard references any more, each node frees by itself
    /// (`kiseki_chunk_cluster::reclaim`): neither one shard's count nor this
    /// node's says that a chunk is unused.
    async fn release(&self, tenant_id: OrgId, removed: &Removed) {
        for chunk_id in &removed.chunks {
            if self.log.counts_chunk_references() {
                let shard = removed.counted_in;
                self.decrement_cluster_refcount(self.log.as_ref(), shard, tenant_id, *chunk_id)
                    .await;
            } else {
                let _ = self.chunks.decrement_refcount(chunk_id).await;
            }
        }
    }

    /// I-C2 (#111, delete half): commit one released chunk's
    /// `cluster_chunk_state` refcount decrement, forwarding to the
    /// shard leader when this node is a follower. Returns the
    /// tombstone signal (`true` iff the entry transitioned to
    /// refcount 0).
    ///
    /// The decrement is a Raft `client_write` — it can ONLY commit on
    /// the shard leader. When the DELETE lands on a follower (the BDD
    /// singleton's leadership churns under CI load; real clusters
    /// route DELETEs to any node), the typed `ForwardToLeader` hint is
    /// re-issued via the #111 forwarder, exactly like the Delete delta
    /// emit. Silently dropping it (the pre-2026-06-11 `unwrap_or(false)`)
    /// leaked the refcount forever: the chunk never tombstoned and the
    /// GC scrub had no signal. Residual failures (no forwarder wired,
    /// election in flight on both hops) return `false` and log at
    /// ERROR — a dropped decrement is a permanent leak until an
    /// operator audit, so it must never be quiet.
    async fn decrement_cluster_refcount(
        &self,
        log: &(dyn LogOps + Send + Sync),
        shard_id: ShardId,
        tenant_id: OrgId,
        chunk_id: ChunkId,
    ) -> bool {
        match log
            .decrement_chunk_refcount(shard_id, tenant_id, chunk_id)
            .await
        {
            Ok(t) => t,
            Err(LogError::ForwardToLeader {
                shard_id: fwd_shard,
                leader_node_id,
            }) => {
                let Some(fwd) = self.forwarder.as_deref() else {
                    tracing::error!(
                        leader = leader_node_id.0,
                        chunk_id = %chunk_id,
                        "gateway delete: cluster refcount decrement needs the shard \
                         leader but no append-forwarder is wired — I-C2 refcount leak",
                    );
                    return false;
                };
                fwd.forward_decrement_chunk_refcount(leader_node_id, fwd_shard, tenant_id, chunk_id)
                    .await
                    .unwrap_or_else(|e| {
                        tracing::error!(
                            error = %e,
                            leader = leader_node_id.0,
                            chunk_id = %chunk_id,
                            "gateway delete: forwarded cluster refcount decrement \
                             FAILED — I-C2 refcount leak (chunk will never tombstone \
                             without operator action)",
                        );
                        false
                    })
            }
            Err(e) => {
                tracing::error!(
                    error = %e,
                    chunk_id = %chunk_id,
                    "gateway delete: cluster refcount decrement FAILED — I-C2 \
                     refcount leak (chunk will never tombstone without operator \
                     action)",
                );
                false
            }
        }
    }
}
