//! ADR-047 `LeaderSink` — the per-shard committer driver (leader-only).
//!
//! Phases 3/4/5a built the pieces this module composes:
//!
//! - [`crate::intent`] — the durable [`IntentStore`] (`pending`, `prune`) and
//!   [`WriteIntent`] / [`PerspectiveSeq`].
//! - [`crate::intent_committer`] — the pure consensus logic:
//!   [`Committer::run`] (drain-all), [`restore_into`] and the synchronous
//!   [`IncorporationSink`] seam.
//! - [`crate::raft_intent_sink`] — the live Raft-log [`IncorporationSink`],
//!   which bridges to the async log via `Handle::block_on` and so MUST be
//!   driven off a dedicated thread, never a tokio worker.
//!
//! **`LeaderSink` driver.** The committer runs ONLY on the shard leader. Its
//! steady state is [`ShardCommitter::drain_local`]: read ALL local pending
//! intents above the F-2 floor, incorporate them ascending, prune. No peer
//! gossip, no watermark. The durability fan prefers the leader but does not
//! need it, so the leader can lack an acked intent: [`ShardCommitter::recover`]
//! restores those from the voters ([`PeerIntentGatherer::gather`]) on
//! election, when a POSIX read barrier asks, and every few seconds (I-L2).
//!
//! The leader-only supervisor that watches Raft leadership, runs `recover()`
//! on becoming leader, and drives `drain_local` (and the follower self-prune)
//! lives in [`crate::raft_shard_store`]; this module provides the building
//! blocks it composes.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::intent::{IntentError, IntentStore, PerspectiveSeq};
use crate::intent_committer::{restore_into, Committer, IncorporationSink};
use crate::round::{require_overlap, Views};

/// What the voters of a shard are asked for.
#[derive(Clone, Copy, Debug)]
pub enum Ask<'a> {
    /// Everything that is pending. With a sequence, each voter promises it
    /// before it answers.
    All(Option<PerspectiveSeq>),
    /// What is pending about these `hashed_key`s (ADR-059 D7).
    About(&'a [[u8; 32]]),
}

/// Asks a shard's other voters for their views (ADR-047 R3-2). The
/// production one is in [`crate::intent_sync`]; tests use a fake.
///
/// Dispatch is generic, not `dyn`: the `async fn` has no object-safe form.
pub trait PeerIntentGatherer: Send + Sync {
    /// The views of the voters that answered, without the local node's. Once
    /// `enough` holds for the answers, the others are waited for only briefly,
    /// and not at all if the question is [`Ask::About`] some keys.
    ///
    /// # Errors
    /// Transport / peer-store failure rendered into [`IntentError`].
    fn gather(
        &self,
        ask: Ask<'_>,
        enough: &(dyn Fn(&Views) -> bool + Sync),
    ) -> impl std::future::Future<Output = Result<Views, IntentError>> + Send;
}

/// The per-shard committer driver (ADR-047 phase 5b-core).
///
/// Owns the local [`IntentStore`] and an [`IncorporationSink`] (the Raft-log
/// bridge in production, a recording fake in tests). Its methods are
/// **synchronous** so that the sink's `Handle::block_on` (in
/// [`crate::raft_intent_sink::RaftLogIncorporationSink`]) is safe on the
/// driver's own dedicated thread (the leader-only supervisor in
/// [`crate::raft_shard_store`] holds it on such a thread).
pub struct ShardCommitter<S: IncorporationSink> {
    local_store: Arc<dyn IntentStore>,
    sink: S,
}

impl<S: IncorporationSink> ShardCommitter<S> {
    /// Build a driver over the local store and sink.
    #[must_use]
    pub fn new(local_store: Arc<dyn IntentStore>, sink: S) -> Self {
        Self { local_store, sink }
    }

    /// Run one steady-state drain-all pass (`LeaderSink` — leader-only).
    ///
    /// Incorporates purely from the local store, with NO peer consultation
    /// ([`Self::recover`] and [`Self::restore_available`] fill it): read all pending above the F-2 floor, append ascending,
    /// prune. See [`Committer::run`].
    ///
    /// # Returns
    /// The number of intents incorporated into the log this pass (`0` if
    /// nothing was above the floor).
    ///
    /// # Errors
    /// Propagates [`IntentError`] from [`IntentStore::pending`],
    /// [`IncorporationSink::incorporate`], or [`IntentStore::prune`] (all via
    /// [`Committer::run`]).
    pub fn drain_local(&mut self) -> Result<usize, IntentError> {
        Committer::run(&*self.local_store, &mut self.sink)
    }

    /// Load every intent acknowledged before `views` were given into the
    /// local store: election recovery and the read barrier's round (gate-1
    /// **O2**). `views` has the local one too. Nothing is restored unless no
    /// acknowledged intent can be missing ([`require_overlap`]).
    ///
    /// It restores unacknowledged intents as well (gate-1 **F-P4-1**). That
    /// is I-L5-safe because the producer stores the chunks first.
    ///
    /// Returns how many the local store did not hold.
    ///
    /// # Errors
    /// [`IntentError::InsufficientQuorum`]; [`IntentError`] from the store.
    pub fn recover(
        &self,
        views: &Views,
        voters: &BTreeSet<u64>,
        min_acks: usize,
    ) -> Result<usize, IntentError> {
        require_overlap(views, voters, min_acks)?;
        self.restore_available(views)
    }

    /// Restore whatever these peers hold that the local store does not,
    /// however few answered: the periodic pull (I-L2). [`Self::recover`]'s
    /// threshold guards a claim that nothing acked is missing. This makes no
    /// such claim, and must not end a term's recovery or serve a barrier.
    ///
    /// # Errors
    /// [`IntentError`] from the local store.
    pub fn restore_available(&self, views: &Views) -> Result<usize, IntentError> {
        let mut restored = 0;
        for view in views.values() {
            restored += restore_into(&*self.local_store, &view.pending)?;
        }
        Ok(restored)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use kiseki_common::ids::{NodeId, OrgId, ShardId};
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};

    use crate::delta::OperationType;
    use crate::intent::{IdempotencyKey, InMemIntentStore, PutOutcome, WriteIntent};
    use crate::intent_committer::RecordingSink;
    use crate::traits::{AppendChunkAndDeltaRequest, AppendDeltaRequest};
    use crate::voter::VoterView;

    fn seq(physical_ms: u64, logical: u32, node: u64) -> PerspectiveSeq {
        PerspectiveSeq(HybridLogicalClock {
            physical_ms,
            logical,
            node_id: NodeId(node),
        })
    }

    fn intent(s: PerspectiveSeq, key: Option<IdempotencyKey>) -> WriteIntent {
        WriteIntent {
            perspective_seq: s,
            idempotency_key: key,
            append: AppendChunkAndDeltaRequest {
                delta: AppendDeltaRequest {
                    shard_id: ShardId(uuid::Uuid::from_u128(1)),
                    tenant_id: OrgId(uuid::Uuid::from_u128(100)),
                    operation: OperationType::Create,
                    timestamp: DeltaTimestamp {
                        hlc: s.0,
                        wall: WallTime {
                            millis_since_epoch: s.0.physical_ms,
                            timezone: "UTC".into(),
                        },
                        quality: ClockQuality::Ntp,
                    },
                    hashed_key: [0u8; 32],
                    chunk_refs: vec![],
                    payload: vec![],
                    has_inline_data: false,
                },
                new_chunks: vec![],
                inline_payloads: vec![],
            },
        }
    }

    fn fill(store: &InMemIntentStore, seqs: &[PerspectiveSeq]) {
        for s in seqs {
            assert_eq!(store.put(intent(*s, None)).unwrap(), PutOutcome::Recorded);
        }
    }

    #[test]
    fn drain_local_drains_full_store() {
        // `LeaderSink`: a leader with a populated store drains it fully into the
        // sink ascending, with no peer reports. PART 8 — the store is NOT
        // pruned here; off-band per-intent prune lives in the supervisor.
        let store = Arc::new(InMemIntentStore::new());
        fill(&store, &[seq(3, 0, 1), seq(1, 0, 1), seq(2, 0, 1)]);
        let mut committer = ShardCommitter::new(store.clone(), RecordingSink::new());

        let n = committer.drain_local().unwrap();
        assert_eq!(n, 3);
        assert_eq!(
            committer.sink.incorporated,
            vec![seq(1, 0, 1), seq(2, 0, 1), seq(3, 0, 1)]
        );
        assert_eq!(
            store.pending_len().unwrap(),
            3,
            "store retains items; supervisor prunes off-band",
        );
    }

    #[test]
    fn drain_local_drains_single_idle_intent() {
        // The B3 case: one pending intent on an idle shard drains on the next
        // pass (the old exclusive watermark would have stalled it).
        let store = Arc::new(InMemIntentStore::new());
        fill(&store, &[seq(9, 0, 1)]);
        let mut committer = ShardCommitter::new(store.clone(), RecordingSink::new());

        let n = committer.drain_local().unwrap();
        assert_eq!(n, 1);
        assert_eq!(committer.sink.incorporated, vec![seq(9, 0, 1)]);
        // Off-band prune lives in the supervisor; committer leaves it.
        assert_eq!(store.pending_len().unwrap(), 1);
    }

    #[test]
    fn drain_local_drains_all_no_floor() {
        // PART 8 — no floor filter; drain everything (SM dedup is the gate).
        // Also: the supervisor (not the committer) prunes, so the store
        // remains populated after `drain_local`.
        let store = Arc::new(InMemIntentStore::new());
        fill(&store, &[seq(2, 0, 1), seq(3, 0, 1)]);
        let sink = RecordingSink::new();
        let mut committer = ShardCommitter::new(store.clone(), sink);

        let n = committer.drain_local().unwrap();
        assert_eq!(n, 2, "drain-all sees both seqs");
        assert_eq!(
            committer.sink.incorporated,
            vec![seq(2, 0, 1), seq(3, 0, 1)]
        );
        // Off-band prune lives in the supervisor; the committer leaves it.
        assert_eq!(store.pending_len().unwrap(), 2);
    }

    fn view(seqs: &[u64]) -> VoterView {
        VoterView {
            pending: seqs.iter().map(|s| intent(seq(*s, 0, 1), None)).collect(),
            ..VoterView::default()
        }
    }

    /// A leader holding 1, whose peers answer `peers`; what it holds after.
    fn recovered(peers: &[(u64, VoterView)], voters: u64) -> Result<Vec<u64>, IntentError> {
        let store = Arc::new(InMemIntentStore::new());
        fill(&store, &[seq(1, 0, 1)]);
        let committer = ShardCommitter::new(store.clone(), RecordingSink::new());
        let mut views = Views::from([(NodeId(1), view(&[1]))]);
        views.extend(peers.iter().map(|(n, v)| (NodeId(*n), v.clone())));
        let done = committer.recover(&views, &(1..=voters).collect(), 2);
        let held = store.pending_seqs().unwrap();
        if done.is_err() {
            assert_eq!(held.len(), 1, "restored though it refused");
        }
        done.map(|_| held.iter().map(|s| s.0.physical_ms).collect())
    }

    #[test]
    fn recovery_holds_what_any_voter_held() {
        let peers = [(2, view(&[2, 3])), (3, view(&[3, 4]))];
        assert_eq!(recovered(&peers, 3).unwrap(), [1, 2, 3, 4]);
        assert_eq!(recovered(&peers[..1], 3).unwrap(), [1, 2, 3]);
    }

    /// Two views meet every acknowledgement of three voters, but not of the
    /// four that a shard has while a drain replaces one (I-V3 review).
    #[test]
    fn recovery_needs_enough_of_the_voters() {
        let peers = [(2, view(&[2]))];
        for (voters, need) in [(4, 3), (6, 5)] {
            match recovered(&peers, voters) {
                Err(IntentError::InsufficientQuorum { have: 2, need: n }) => assert_eq!(n, need),
                other => panic!("{voters} voters: {other:?}"),
            }
        }
        recovered(&[], 3).unwrap_err();
    }

    /// I-L2 review: the pull takes what is there, however few answered.
    #[test]
    fn restore_available_does_not_need_the_overlap() {
        let store = Arc::new(InMemIntentStore::new());
        fill(&store, &[seq(1, 0, 1)]);
        let committer = ShardCommitter::new(store.clone(), RecordingSink::new());
        let views = Views::from([(NodeId(2), view(&[1, 2])), (NodeId(3), view(&[1, 2]))]);
        assert_eq!(committer.restore_available(&views).unwrap(), 1);
        assert_eq!(committer.restore_available(&views).unwrap(), 0);
        assert_eq!(store.pending_len().unwrap(), 2);
    }
}
