//! ADR-047 — write intents: the quorum-durable floor + perspective ordering.
//!
//! A [`WriteIntent`] is the durable record fanned to a shard's quorum
//! **before the client is acked** (the universal no-loss floor, I-L2/I-CS1),
//! carrying an ingress-assigned [`PerspectiveSeq`] that fixes the eventual
//! Raft apply order. Decoupling the ack from the Raft consensus round is the
//! ADR-047 write-path relaxation.
//!
//! This module is the **foundational layer**: the perspective sequence, the
//! intent record, the [`IntentStore`] trait, and an in-memory + durable
//! implementation. As of 2026-05-30 it is wired live: decoupled-ack is THE
//! write path for async-eligible surfaces (S3, Native) — no capability gate.
//! POSIX surfaces (NFS, FUSE) keep the synchronous semantic via
//! `WriteSurface::is_async_ack_eligible` (ADR-013/014).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use fjall::{Database, Keyspace, KeyspaceCreateOptions, OwnedWriteBatch, PersistMode};
use futures::future::BoxFuture;
use kiseki_common::ids::{NodeId, ShardId};
use kiseki_common::locks::LockOrDie;
use kiseki_common::time::HybridLogicalClock;
use kiseki_proto::v1::AppendChunkAndDeltaRequest as ProtoChunkAppendReq;
use prost::Message;
use tokio::sync::{mpsc, oneshot};

use crate::fence::{FenceOrder, FenceStamp};
use crate::grpc::{append_chunk_and_delta_request_to_proto, proto_to_append_chunk_and_delta};
use crate::traits::AppendChunkAndDeltaRequest;
use crate::voter::{Applied, VoterView};

/// Errors from a durable [`IntentStore`].
///
/// The in-memory implementation never fails; the trait is fallible so
/// the fjall-backed [`FjallIntentStore`] can surface real I/O and
/// codec faults. Variants carry a `String` rather than the source error
/// so callers outside this crate (and the in-memory tests) need not
/// depend on `fjall` or `prost` to match on the cause.
#[derive(Debug, thiserror::Error)]
pub enum IntentError {
    /// Underlying fjall LSM error (open, get, batch, commit, persist).
    #[error("intent fjall: {0}")]
    Fjall(String),

    /// Encode/decode fault: a truncated value frame, an unparseable
    /// proto, a malformed seq-key, or an unsupported on-disk format
    /// version (the F-4 forward-compat guard).
    #[error("intent codec: {0}")]
    Codec(String),

    /// Too few voters answered to be sure that every acknowledged intent is
    /// among the answers ([`crate::round::require_overlap`]). The round
    /// refuses rather than miss one.
    #[error("intent recovery: {have} complete voters answered, {need} needed")]
    InsufficientQuorum {
        /// Voters that answered and lost nothing.
        have: usize,
        /// How many of them it takes ([`crate::round::overlap`]).
        need: usize,
    },

    /// Appending an incorporated intent into the Raft log failed (ADR-047
    /// phase 5a). Carries the underlying append/Raft error rendered to a
    /// `String` so the [`IncorporationSink`](crate::intent_committer::IncorporationSink)
    /// seam need not leak `LogError` into callers that match on `IntentError`.
    #[error("intent incorporation into the log failed: {0}")]
    Incorporate(String),

    /// I-V3 (adversary F2): the store is sealed ahead of its voter's
    /// removal and acknowledges no new intent. A non-ack, never a durable
    /// copy.
    #[error("intent store sealed: its voter is being removed")]
    Sealed,

    /// The store cannot be sealed (it is not a
    /// [`crate::intent_seal::SealableIntentStore`]). A drain treats it as a
    /// refusal and does not remove the voter.
    #[error("intent store cannot be sealed")]
    NotSealable,

    /// The voter's durable record could not be stored (ADR-047 R3-3).
    #[error("intent voter record: {0}")]
    Voter(#[from] std::io::Error),
}

impl From<fjall::Error> for IntentError {
    fn from(e: fjall::Error) -> Self {
        IntentError::Fjall(e.to_string())
    }
}

/// Ingress-assigned total order for a write (ADR-047 §1).
///
/// Wraps the [`HybridLogicalClock`], whose `(physical_ms, logical, node_id)`
/// ordering is a deterministic global total order even when intents are
/// recorded leaderless across different ingress nodes — the basis for
/// last-writer-wins resolution without a synchronous consensus round.
#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct PerspectiveSeq(pub HybridLogicalClock);

/// The form a client holds (I-V5): `<physical_ms>.<logical>.<node_id>`.
impl std::fmt::Display for PerspectiveSeq {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let HybridLogicalClock {
            physical_ms,
            logical,
            node_id,
        } = self.0;
        write!(f, "{physical_ms}.{logical}.{}", node_id.0)
    }
}

/// A text that is not a [`PerspectiveSeq`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("not a perspective sequence")]
pub struct NotAPerspectiveSeq;

impl std::str::FromStr for PerspectiveSeq {
    type Err = NotAPerspectiveSeq;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut parts = text.split('.');
        let mut next = || parts.next().ok_or(NotAPerspectiveSeq);
        let physical_ms = next()?.parse().map_err(|_| NotAPerspectiveSeq)?;
        let logical = next()?.parse().map_err(|_| NotAPerspectiveSeq)?;
        let node = next()?.parse().map_err(|_| NotAPerspectiveSeq)?;
        if parts.next().is_some() {
            return Err(NotAPerspectiveSeq);
        }
        Ok(Self(HybridLogicalClock {
            physical_ms,
            logical,
            node_id: NodeId(node),
        }))
    }
}

/// Client-supplied idempotency key — stable across retries and re-ingress on
/// a different node (ADR-047 §5 / gate-1 O3). The *server* perspective seq is
/// NOT used for dedup because it differs per ingress.
pub type IdempotencyKey = [u8; 16];

/// The quorum-durable intent (ADR-047 §2): the unit fanned to `min_acks`
/// replicas and recorded before ack. Carries the order (`perspective_seq`)
/// and the built append (chunk refs + the metadata delta).
///
/// A Create says nothing about any other name than the one that its key stands
/// for: a rights barrier for others does not wait for it (ADR-059 D7). A new
/// version of a file that may have been renamed is not that, and goes to the log
/// at once.
#[derive(Clone, Debug)]
pub struct WriteIntent {
    /// The ingress-assigned order.
    pub perspective_seq: PerspectiveSeq,
    /// Client idempotency key, if supplied. `None` is never deduplicated.
    pub idempotency_key: Option<IdempotencyKey>,
    /// The built append (data references + the metadata delta).
    pub append: AppendChunkAndDeltaRequest,
}

impl WriteIntent {
    /// What a store that holds this intent answers to `other`, which has the
    /// same seq. A seq is minted once (ADR-047 R3-0), so it is this intent
    /// again. If it is not, `other` must not be acknowledged: the shard's log
    /// takes one write per seq.
    fn held_for(&self, other: &Self) -> PutOutcome {
        let (held, given) = (&self.append.delta, &other.append.delta);
        if held.hashed_key == given.hashed_key && held.payload == given.payload {
            return PutOutcome::Recorded;
        }
        tracing::error!(seq = ?self.perspective_seq, "two writes have one perspective sequence");
        PutOutcome::Duplicate(self.perspective_seq)
    }
}

/// Outcome of [`IntentStore::put`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PutOutcome {
    /// Newly recorded at the intent's perspective seq.
    Recorded,
    /// A prior intent with the same idempotency key already exists — this is
    /// a duplicate (retry / re-ingress). Carries the original's seq.
    /// Also the answer when the store holds another write under the same seq.
    Duplicate(PerspectiveSeq),
    /// The voter may not acknowledge this intent and did not store it: its
    /// promise covers the seq, or the seq is too far ahead of the clock
    /// (ADR-047 R3-3).
    Refused,
}

impl PutOutcome {
    /// Whether the store holds the intent it was given. After a
    /// [`PutOutcome::Duplicate`] it holds another, so it is no copy of this
    /// one and counts toward no acknowledgement (I-L2).
    #[must_use]
    pub fn is_held(self) -> bool {
        matches!(self, Self::Recorded)
    }
}

/// Per-shard intent store (ADR-047 §2).
///
/// The durable, quorum-replicated implementation lands in a later phase; this
/// trait + [`InMemIntentStore`] are the foundation. `&self` (interior-mutable)
/// so the quorum-write path is not serialized — mirroring the post-#137
/// `ChunkOps` shape.
pub trait IntentStore: Send + Sync {
    /// Record an intent. Idempotent on `idempotency_key`: a duplicate key
    /// returns [`PutOutcome::Duplicate`] with the original seq and does NOT
    /// add a second entry (ADR-047 §5 / O3). A `None` key is never deduped.
    ///
    /// # Errors
    /// Backing-store I/O or codec failure (durable impls only).
    fn put(&self, intent: WriteIntent) -> Result<PutOutcome, IntentError>;

    /// Batched variant of [`put`] — the producer's intent-fan coalescer
    /// submits up to `KISEKI_INTENT_FAN_BATCH_MAX` intents per call so the
    /// durable backing store amortises one mutex acquisition + one batch
    /// commit + one WAL sync across the whole batch instead of N independent
    /// `put` calls. The default fallback walks `put` per element for
    /// foundational/test impls that do not need batching.
    ///
    /// Returns one [`PutOutcome`] per input intent, in input order
    /// (idempotent-duplicates remain visible per-element). On error the
    /// whole batch fails — callers may retry the unrecorded tail (the
    /// receiver's coalescer ack-distribution treats an error as a non-ack
    /// for every PUT in the batch).
    ///
    /// W12 (2026-06-02): the 2026-06-02 GCP W11 A/B showed the producer-side
    /// `intent_put` fan at 22 k RPC/s × 158 ms = 3 500 in-flight per cluster.
    /// Each receiver paid one fjall WAL sync per PUT; batching N intents
    /// into one commit collapses that to one sync per N PUTs.
    ///
    /// # Errors
    /// Backing-store I/O or codec failure (durable impls only).
    fn put_batch(&self, intents: Vec<WriteIntent>) -> Result<Vec<PutOutcome>, IntentError> {
        let mut out = Vec::with_capacity(intents.len());
        for intent in intents {
            out.push(self.put(intent)?);
        }
        Ok(out)
    }

    /// Async submission variant of [`IntentStore::put_batch`] for the
    /// two hot call sites (the producer-side intent-fan coalescer's
    /// local put and the inbound peer `intent_put` handler). The default
    /// runs [`IntentStore::put_batch`] inline before returning a ready
    /// future — foundational/test impls stay synchronous with zero task
    /// hops. [`FjallIntentStore`] overrides it to route through its
    /// dedicated commit thread (GH #228) so concurrently-submitted
    /// flushes group-commit into ONE fjall batch + ONE WAL sync.
    ///
    /// Resolves with one [`PutOutcome`] per input intent in input order,
    /// exactly like [`IntentStore::put_batch`]; the future completes
    /// only once the batch is durably committed (the honest ack point).
    ///
    /// # Errors
    /// Backing-store I/O or codec failure (durable impls only).
    fn submit_batch(
        &self,
        intents: Vec<WriteIntent>,
    ) -> BoxFuture<'_, Result<Vec<PutOutcome>, IntentError>> {
        let res = self.put_batch(intents);
        Box::pin(std::future::ready(res))
    }

    /// I-V3 (adversary F2): seal the store against new acks, then return
    /// this voter's view. Every ack either completes before the seal (and is
    /// in the view) or is refused. The default refuses: a store that cannot
    /// be sealed must not let its voter be removed.
    ///
    /// `stamp`: when the leader asked. A leader of an older version does not
    /// say, and nobody lifts its seal.
    ///
    /// # Errors
    /// [`IntentError::NotSealable`] by default; backing-store faults; the seal
    /// was lifted by a later request.
    fn seal_and_view(
        &self,
        _stamp: Option<FenceStamp>,
    ) -> BoxFuture<'_, Result<VoterView, IntentError>> {
        Box::pin(std::future::ready(Err(IntentError::NotSealable)))
    }

    /// The voter stays (ADR-047 R3-9): the store may acknowledge again. Durable.
    ///
    /// # Errors
    /// [`IntentError::NotSealable`] by default; it cannot be stored, or a
    /// later request sealed the store.
    fn lift_seal(&self, _stamp: FenceStamp) -> BoxFuture<'_, Result<(), IntentError>> {
        Box::pin(std::future::ready(Err(IntentError::NotSealable)))
    }

    /// Fence a voter or lift its fence, durably (ADR-047 R3-9). The copies of
    /// a fenced voter count for no acknowledgement.
    ///
    /// # Errors
    /// [`IntentError::NotSealable`] by default; it cannot be stored, or a
    /// later request was seen.
    fn set_fence(&self, _order: FenceOrder) -> Result<(), IntentError> {
        Err(IntentError::NotSealable)
    }

    /// The fenced voters. Whoever answers a put reads this after the put is
    /// stored, and passes it on with the answer.
    fn fenced(&self) -> Vec<u64> {
        Vec::new()
    }

    /// This voter's view (ADR-047 R3-2). With a `promise`, first promise
    /// durably to acknowledge nothing at or below it: an ack given before is
    /// in the view, a later one is refused. The default promises nothing.
    ///
    /// # Errors
    /// [`IntentError::NotSealable`] for a store that cannot promise;
    /// backing-store faults.
    fn view(
        &self,
        promise: Option<PerspectiveSeq>,
    ) -> BoxFuture<'_, Result<VoterView, IntentError>> {
        let view = match promise {
            Some(_) => Err(IntentError::NotSealable),
            None => self.pending().map(|pending| VoterView {
                pending,
                ..VoterView::default()
            }),
        };
        Box::pin(std::future::ready(view))
    }

    /// The shard's state, as applied here. Nothing at or below its floor or in
    /// the half that a split moves is acknowledged any more.
    ///
    /// # Errors
    /// The voter's record cannot be stored. It acknowledges nothing then.
    fn applied<'a>(&'a self, here: &'a Applied) -> BoxFuture<'a, Result<(), IntentError>> {
        let _ = here;
        Box::pin(std::future::ready(Ok(())))
    }

    /// The shard that this one is split from, while it has no birth (ADR-033
    /// §3a). Nothing is acknowledged before.
    fn awaits_birth(&self) -> Option<ShardId> {
        None
    }

    /// The number of a loss that is not made good: intents this voter was
    /// counted for may be missing (ADR-047 R3-3).
    fn loss(&self) -> Option<u64> {
        None
    }

    /// Loss number `loss` is made good: the log has what was missing.
    ///
    /// # Errors
    /// The voter's record cannot be stored.
    fn restored(&self, loss: u64) -> Result<(), IntentError> {
        let _ = loss;
        Ok(())
    }

    /// Acknowledge nothing more, sync, and note that nothing was lost.
    ///
    /// # Errors
    /// Something could not be synced. The next boot counts as a loss then.
    fn stop(&self) -> Result<(), IntentError> {
        Ok(())
    }

    /// Pending (un-incorporated) intents, ascending by perspective seq — the
    /// order the async committer applies them (ADR-047 §3).
    ///
    /// # Errors
    /// Backing-store I/O or codec failure (durable impls only).
    fn pending(&self) -> Result<Vec<WriteIntent>, IntentError>;

    /// The seqs of [`Self::pending`], without the intents.
    ///
    /// # Errors
    /// Backing-store I/O or codec failure (durable impls only).
    fn pending_seqs(&self) -> Result<Vec<PerspectiveSeq>, IntentError> {
        let pending = self.pending()?;
        Ok(pending.iter().map(|i| i.perspective_seq).collect())
    }

    /// Lowest pending perspective seq — this replica's contribution to the
    /// stability watermark (ADR-047 §3; the watermark advances on a *majority*
    /// low-water-mark per gate-1 F-1). `None` if nothing is pending.
    ///
    /// # Errors
    /// Backing-store I/O or codec failure (durable impls only).
    fn next_pending_seq(&self) -> Result<Option<PerspectiveSeq>, IntentError>;

    /// Highest pending perspective seq, `None` if nothing is pending. The
    /// I-V3 read barrier snapshots it, then waits until
    /// [`Self::next_pending_seq`] has moved past it: every intent pending
    /// when the read began has then left the store, which happens only
    /// once it is incorporated (self-prune removes applied seqs).
    ///
    /// # Errors
    /// Backing-store I/O or codec failure (durable impls only).
    fn last_pending_seq(&self) -> Result<Option<PerspectiveSeq>, IntentError> {
        Ok(self.pending()?.last().map(|i| i.perspective_seq))
    }

    /// The pending intents with one of these `hashed_key`s. What the rights
    /// barrier waits for (ADR-059 D7).
    ///
    /// # Errors
    /// Backing-store I/O or codec failure (durable impls only).
    fn pending_about(&self, keys: &[[u8; 32]]) -> Result<Vec<WriteIntent>, IntentError> {
        let mut pending = self.pending()?;
        pending.retain(|i| keys.contains(&i.append.delta.hashed_key));
        Ok(pending)
    }

    /// The sequences of [`Self::pending_about`], for whoever asks again and again
    /// until they are gone.
    ///
    /// # Errors
    /// As [`Self::pending`].
    fn seqs_about(&self, keys: &[[u8; 32]]) -> Result<Vec<PerspectiveSeq>, IntentError> {
        let about = self.pending_about(keys)?;
        Ok(about.iter().map(|intent| intent.perspective_seq).collect())
    }

    /// As [`Self::view`] without a promise, but of what is pending it has only
    /// what is about `keys`.
    ///
    /// # Errors
    /// Backing-store faults.
    fn view_about(&self, keys: &[[u8; 32]]) -> Result<VoterView, IntentError> {
        Ok(VoterView {
            pending: self.pending_about(keys)?,
            ..VoterView::default()
        })
    }

    /// Drop intents up to and including `up_to` once incorporated into the
    /// Raft log. Pruning is an optimization derivable from the log, never a
    /// correctness dependency (ADR-047 §F-2 — recovery re-derives from the
    /// log's recent-incorporated set).
    ///
    /// # Errors
    /// Backing-store I/O or codec failure (durable impls only).
    fn prune(&self, up_to: PerspectiveSeq) -> Result<(), IntentError>;

    /// Drop one specific intent by exact perspective-seq. Used by the
    /// supervisor's self-prune, for intents that this replica's state machine
    /// has settled (ADR-047 R3-5).
    /// No-op if no intent with `seq` is present (idempotent).
    ///
    /// # Errors
    /// Backing-store I/O or codec failure (durable impls only).
    fn remove_seq(&self, seq: PerspectiveSeq) -> Result<(), IntentError>;

    /// Batched variant of [`remove_seq`] — the supervisor's self-prune calls
    /// this once per tick.
    /// Each seq is treated independently and idempotently (a missing seq is a
    /// no-op, identical to calling `remove_seq` per element). Durable impls
    /// MUST commit the whole batch atomically (one WAL write); the default
    /// fallback walks `remove_seq` for foundational/test impls that do not
    /// need batching.
    ///
    /// The 2026-06-02 GCP profile run showed `remove_seq` consuming 71.75 %
    /// of every storage-node core when called per-element — every call paid
    /// one mutex acquisition + one fjall `get` + one batch commit. Batching
    /// collapses that to one mutex + one commit per supervisor tick.
    ///
    /// # Errors
    /// Backing-store I/O or codec failure (durable impls only). On error the
    /// store MAY have partially applied earlier seqs; the supervisor logs
    /// + retries next tick (`remove_seq` semantics are idempotent).
    fn remove_seqs(&self, seqs: &[PerspectiveSeq]) -> Result<(), IntentError> {
        for &seq in seqs {
            self.remove_seq(seq)?;
        }
        Ok(())
    }

    /// Durability barrier: force buffered intent writes to stable
    /// storage. The gateway's `fsync_pending` hook chain calls this so
    /// POSIX `fsync(2)` keeps its "on disk now" contract while the
    /// per-write path runs at the I-L5 group-commit point (#212).
    /// No-op for in-memory / always-synced impls.
    ///
    /// # Errors
    /// Backing-store I/O failure (durable impls only).
    fn flush(&self) -> Result<(), IntentError> {
        Ok(())
    }

    /// Pending count — observability + backpressure (ADR-047 §F-6).
    ///
    /// # Errors
    /// Backing-store I/O or codec failure (durable impls only).
    fn pending_len(&self) -> Result<usize, IntentError>;
}

/// In-memory [`IntentStore`] — the foundational + test implementation.
/// Interior-mutable behind a `Mutex`; the durable store shards and replicates
/// instead.
#[derive(Default)]
pub struct InMemIntentStore {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    by_seq: BTreeMap<PerspectiveSeq, WriteIntent>,
    by_key: HashMap<IdempotencyKey, PerspectiveSeq>,
}

impl Inner {
    fn put(&mut self, intent: WriteIntent) -> PutOutcome {
        if let Some(held) = self.by_seq.get(&intent.perspective_seq) {
            return held.held_for(&intent);
        }
        if let Some(key) = intent.idempotency_key {
            if let Some(&existing) = self.by_key.get(&key) {
                return PutOutcome::Duplicate(existing);
            }
            self.by_key.insert(key, intent.perspective_seq);
        }
        self.by_seq.insert(intent.perspective_seq, intent);
        PutOutcome::Recorded
    }
}

impl InMemIntentStore {
    /// Empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl IntentStore for InMemIntentStore {
    fn put(&self, intent: WriteIntent) -> Result<PutOutcome, IntentError> {
        let mut g = self.inner.lock().lock_or_die("intent_store.inner");
        Ok(g.put(intent))
    }

    fn put_batch(&self, intents: Vec<WriteIntent>) -> Result<Vec<PutOutcome>, IntentError> {
        if intents.is_empty() {
            return Ok(Vec::new());
        }
        let mut g = self.inner.lock().lock_or_die("intent_store.inner");
        Ok(intents.into_iter().map(|i| g.put(i)).collect())
    }

    fn pending(&self) -> Result<Vec<WriteIntent>, IntentError> {
        Ok(self
            .inner
            .lock()
            .lock_or_die("intent_store.inner")
            .by_seq
            .values()
            .cloned()
            .collect())
    }

    fn next_pending_seq(&self) -> Result<Option<PerspectiveSeq>, IntentError> {
        Ok(self
            .inner
            .lock()
            .lock_or_die("intent_store.inner")
            .by_seq
            .keys()
            .next()
            .copied())
    }

    fn prune(&self, up_to: PerspectiveSeq) -> Result<(), IntentError> {
        let mut g = self.inner.lock().lock_or_die("intent_store.inner");
        // Intents with seq ≤ up_to are incorporated into the Raft log; keep
        // only the strictly-greater remainder.
        g.by_seq.retain(|&s, _| s > up_to);
        // Drop dedup entries whose seq is no longer pending.
        let live: std::collections::HashSet<PerspectiveSeq> = g.by_seq.keys().copied().collect();
        g.by_key.retain(|_, seq| live.contains(seq));
        Ok(())
    }

    fn remove_seq(&self, seq: PerspectiveSeq) -> Result<(), IntentError> {
        let mut g = self.inner.lock().lock_or_die("intent_store.inner");
        if let Some(intent) = g.by_seq.remove(&seq) {
            if let Some(key) = intent.idempotency_key {
                // Only drop the dedup pointer if it still maps to *this* seq —
                // a later put with the same key (unlikely but defensible)
                // already replaced it and must not lose its pointer.
                if g.by_key.get(&key).copied() == Some(seq) {
                    g.by_key.remove(&key);
                }
            }
        }
        Ok(())
    }

    fn remove_seqs(&self, seqs: &[PerspectiveSeq]) -> Result<(), IntentError> {
        if seqs.is_empty() {
            return Ok(());
        }
        let mut g = self.inner.lock().lock_or_die("intent_store.inner");
        for &seq in seqs {
            if let Some(intent) = g.by_seq.remove(&seq) {
                if let Some(key) = intent.idempotency_key {
                    if g.by_key.get(&key).copied() == Some(seq) {
                        g.by_key.remove(&key);
                    }
                }
            }
        }
        Ok(())
    }

    fn pending_len(&self) -> Result<usize, IntentError> {
        Ok(self
            .inner
            .lock()
            .lock_or_die("intent_store.inner")
            .by_seq
            .len())
    }
}

// ---------------------------------------------------------------------------
// Durable fjall-backed IntentStore (ADR-047 phase 2)
// ---------------------------------------------------------------------------

/// On-disk value-frame version. Bumped only when the value layout (NOT
/// the embedded proto, which carries its own forward-compat) changes.
const VALUE_VERSION: u8 = 1;

/// On-disk format version persisted in `meta["format_version"]`. The
/// F-4 forward-compat guard: opening a store written by a newer,
/// incompatible binary fails loudly rather than silently mis-reading.
const FORMAT_VERSION: u32 = 2;

/// Meta record: BE-u64 list of live intent-epoch numbers (#267 item 0).
const META_EPOCHS_KEY: &[u8] = b"epochs";
/// Meta record: encoded seq-key bound — entries with key strictly
/// below it are incorporated (reopen skips them; #267 item 0).
const META_WM_KEY: &[u8] = b"incorporated_below";

/// Inserts per intent epoch before rotation
/// (`KISEKI_INTENT_EPOCH_ROTATE`, default 8192). Small epochs keep the
/// active keyspace's LSM permanently shallow; sealed epochs are
/// DROPPED whole once fully incorporated — zero tombstones, zero
/// compaction of dead intents (GH #266: tombstone-churn write stalls
/// were the measured 35 ms → 1 s ack-path wall).
fn epoch_rotate_from_env() -> u64 {
    std::env::var("KISEKI_INTENT_EPOCH_ROTATE")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n: &u64| *n >= 1)
        .unwrap_or(8192)
}

fn epoch_ks_name(no: u64) -> String {
    format!("intents-{no}")
}

fn encode_epoch_list(nos: &[u64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nos.len() * 8);
    for n in nos {
        out.extend_from_slice(&n.to_be_bytes());
    }
    out
}

fn decode_epoch_list(bytes: &[u8]) -> Result<Vec<u64>, IntentError> {
    if bytes.len() % 8 != 0 {
        return Err(IntentError::Codec("epoch list length".to_string()));
    }
    Ok(bytes
        .chunks_exact(8)
        .map(|c| u64::from_be_bytes(c.try_into().expect("chunk is 8 bytes")))
        .collect())
}

/// Rotating intent-epoch state (#267 item 0). All mutation happens
/// under `StoreCore::mutations`; this inner mutex only guards the
/// handle swap so the commit path can clone the active handle cheaply.
struct EpochSet {
    active_no: u64,
    active: Keyspace,
    /// Inserts into the ACTIVE epoch since it was created.
    active_inserts: u64,
    /// Sealed (rotated-out) epochs still holding live intents.
    sealed: Vec<(u64, Keyspace)>,
    /// Live (pending, not yet incorporated) intent count per epoch.
    live: HashMap<u64, u64>,
    rotate_threshold: u64,
    /// Cached copy of the durable `incorporated_below` watermark
    /// (empty = unset). The COMMIT path consults it: a batch whose
    /// minimum seq-key falls BELOW the watermark (late lower seq from
    /// another ingress's HLC, or an election-recovery restore) must
    /// LOWER the durable watermark in the same atomic batch, or the
    /// acked intent would be silently skipped on reopen (adversary
    /// finding 1 — acked-write loss with no crash required).
    /// Watermark regression only ever resurrects MORE on reopen,
    /// which the ADR-047 replay contract absorbs.
    wm: Vec<u8>,
}
const KS_IDEM: &str = "idem";
const KS_META: &str = "meta";
const META_FORMAT_VERSION_KEY: &[u8] = b"format_version";

/// Width of an encoded seq-key: `physical_ms` (8) ‖ `logical` (4) ‖
/// `node_id` (8). Big-endian throughout so byte-lexicographic order on
/// the key == [`PerspectiveSeq`]'s `Ord`, and a forward `iter()` yields
/// ascending perspective order with no in-memory sort.
const SEQ_KEY_LEN: usize = 8 + 4 + 8;

/// Encode a [`PerspectiveSeq`] into its 20-byte, order-preserving key.
///
/// Big-endian `physical_ms` ‖ `logical` ‖ `node_id` mirrors the derived
/// lexicographic `Ord` on `(physical_ms, logical, node_id)`, so the
/// `intents` keyspace iterates in ascending perspective order.
#[must_use]
fn encode_seq_key(seq: PerspectiveSeq) -> [u8; SEQ_KEY_LEN] {
    let hlc = seq.0;
    let mut out = [0u8; SEQ_KEY_LEN];
    out[0..8].copy_from_slice(&hlc.physical_ms.to_be_bytes());
    out[8..12].copy_from_slice(&hlc.logical.to_be_bytes());
    out[12..20].copy_from_slice(&hlc.node_id.0.to_be_bytes());
    out
}

/// Decode a 20-byte seq-key back into a [`PerspectiveSeq`].
///
/// # Errors
/// [`IntentError::Codec`] if the slice is not exactly [`SEQ_KEY_LEN`].
fn decode_seq_key(bytes: &[u8]) -> Result<PerspectiveSeq, IntentError> {
    if bytes.len() != SEQ_KEY_LEN {
        return Err(IntentError::Codec(format!(
            "seq-key must be {SEQ_KEY_LEN} bytes, got {}",
            bytes.len()
        )));
    }
    // Widths are checked above, so the fixed-window try_into never fails.
    let physical_ms = u64::from_be_bytes(
        bytes[0..8]
            .try_into()
            .map_err(|_| IntentError::Codec("seq-key physical_ms".to_string()))?,
    );
    let logical = u32::from_be_bytes(
        bytes[8..12]
            .try_into()
            .map_err(|_| IntentError::Codec("seq-key logical".to_string()))?,
    );
    let node = u64::from_be_bytes(
        bytes[12..20]
            .try_into()
            .map_err(|_| IntentError::Codec("seq-key node_id".to_string()))?,
    );
    Ok(PerspectiveSeq(HybridLogicalClock {
        physical_ms,
        logical,
        node_id: NodeId(node),
    }))
}

/// Encode the durable value frame for an intent.
///
/// Layout: `[version: u8][has_idem: u8][idem: 16B if has][proto_len: u32
/// BE][proto bytes]`, where the proto is the
/// [`append_chunk_and_delta_request_to_proto`] form of `intent.append`.
/// The `perspective_seq` is NOT stored in the value — it is the key, so
/// it is reconstructed from the key on decode (single source of truth,
/// no drift possible).
fn encode_value(intent: &WriteIntent) -> Vec<u8> {
    let proto = append_chunk_and_delta_request_to_proto(&intent.append).encode_to_vec();
    let proto_len = u32::try_from(proto.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(2 + 16 + 4 + proto.len());
    out.push(VALUE_VERSION);
    match intent.idempotency_key {
        Some(key) => {
            out.push(1);
            out.extend_from_slice(&key);
        }
        None => out.push(0),
    }
    out.extend_from_slice(&proto_len.to_be_bytes());
    out.extend_from_slice(&proto);
    out
}

/// The idempotency key and the built append, decoded from a value frame.
/// The perspective seq lives in the row key, so it is supplied by the
/// caller (from [`decode_seq_key`]) when reassembling the [`WriteIntent`].
struct DecodedValue {
    idempotency_key: Option<IdempotencyKey>,
    append: AppendChunkAndDeltaRequest,
}

/// Decode a value frame written by [`encode_value`].
///
/// # Errors
/// [`IntentError::Codec`] on a truncated frame, an unknown value
/// version, or an unparseable embedded proto.
fn decode_value(bytes: &[u8]) -> Result<DecodedValue, IntentError> {
    let mut cur = bytes;
    let version = take_u8(&mut cur, "value version")?;
    if version != VALUE_VERSION {
        return Err(IntentError::Codec(format!(
            "unsupported intent value version {version}"
        )));
    }
    let has_idem = take_u8(&mut cur, "value has_idem")?;
    let idempotency_key = match has_idem {
        0 => None,
        1 => {
            let key = take_array16(&mut cur)?;
            Some(key)
        }
        other => {
            return Err(IntentError::Codec(format!(
                "value has_idem must be 0 or 1, got {other}"
            )));
        }
    };
    let proto_len = take_u32(&mut cur, "value proto_len")? as usize;
    if cur.len() != proto_len {
        return Err(IntentError::Codec(format!(
            "value proto_len {proto_len} != remaining {}",
            cur.len()
        )));
    }
    let proto = ProtoChunkAppendReq::decode(cur)
        .map_err(|e| IntentError::Codec(format!("intent proto decode: {e}")))?;
    let append = proto_to_append_chunk_and_delta(proto).map_err(IntentError::Codec)?;
    Ok(DecodedValue {
        idempotency_key,
        append,
    })
}

fn take_u8(cur: &mut &[u8], what: &str) -> Result<u8, IntentError> {
    let (head, rest) = cur
        .split_first()
        .ok_or_else(|| IntentError::Codec(format!("truncated {what}")))?;
    *cur = rest;
    Ok(*head)
}

fn take_u32(cur: &mut &[u8], what: &str) -> Result<u32, IntentError> {
    if cur.len() < 4 {
        return Err(IntentError::Codec(format!("truncated {what}")));
    }
    let (head, rest) = cur.split_at(4);
    *cur = rest;
    let arr: [u8; 4] = head
        .try_into()
        .map_err(|_| IntentError::Codec(format!("truncated {what}")))?;
    Ok(u32::from_be_bytes(arr))
}

fn take_array16(cur: &mut &[u8]) -> Result<[u8; 16], IntentError> {
    if cur.len() < 16 {
        return Err(IntentError::Codec("truncated value idem key".to_string()));
    }
    let (head, rest) = cur.split_at(16);
    *cur = rest;
    head.try_into()
        .map_err(|_| IntentError::Codec("truncated value idem key".to_string()))
}

/// In-memory mirror of the pending intent set + idempotency-key index.
///
/// W11 (2026-06-02): the 2026-06-02 GCP profile showed `FjallIntentStore::
/// remove_seqs` still consuming 70.5 % of every storage-node core AFTER the
/// W7 batching — the per-element fjall `get` inside the batch loop was
/// burning CPU on **already-pruned no-op snapshot entries**. This struct
/// keeps a memory mirror of the durable state so the hot-path operations
/// (`pending`, `next_pending_seq`, `pending_len`, and the dedup check in
/// `put`) skip fjall entirely, and `remove_seqs` / `remove_seq` / `prune`
/// only touch fjall for seqs actually present.
///
/// The fjall keyspaces stay the SOURCE OF TRUTH: the index is rebuilt from
/// a one-time scan at `open()` and kept consistent on every mutation by
/// updating it AFTER a successful fjall commit (under the existing
/// `mutations` mutex). A crash before commit leaves both untouched; a
/// crash after commit but before index update is fine because the next
/// `open()` rebuilds from fjall.
#[derive(Default)]
#[allow(clippy::struct_field_names)] // each is an index, by what it says
struct PendingIndex {
    /// Seq → (intent, epoch-number it durably lives in). `BTreeMap` so
    /// iteration is ascending (matches `pending()`'s contract) and
    /// `range(..=k)` drives `prune`'s cutoff walk. The epoch tag drives
    /// the per-epoch live counters that trigger whole-keyspace drops
    /// (#267 item 0).
    by_seq: BTreeMap<PerspectiveSeq, (WriteIntent, u64)>,
    /// Idempotency key → its current seq, for ADR-047 §5 / O3 dedup
    /// without touching the durable `idem` keyspace.
    by_idem: HashMap<IdempotencyKey, PerspectiveSeq>,
    /// `hashed_key` → the seqs that are about it (ADR-059 D7).
    by_key: HashMap<[u8; 32], BTreeSet<PerspectiveSeq>>,
}

impl PendingIndex {
    fn insert(&mut self, intent: WriteIntent, epoch: u64) {
        let (seq, key) = (intent.perspective_seq, intent.append.delta.hashed_key);
        self.by_key.entry(key).or_default().insert(seq);
        self.by_seq.insert(seq, (intent, epoch));
    }

    /// The epoch that it was in.
    fn remove(&mut self, seq: PerspectiveSeq) -> Option<u64> {
        let (intent, epoch) = self.by_seq.remove(&seq)?;
        let key = intent.append.delta.hashed_key;
        if let Some(seqs) = self.by_key.get_mut(&key) {
            seqs.remove(&seq);
            if seqs.is_empty() {
                self.by_key.remove(&key);
            }
        }
        Some(epoch)
    }
}

/// Pre-encoded per-intent state for the durable write path: the
/// order-preserving seq-key + the encoded value frame, computed BEFORE
/// the `mutations` mutex is taken (and, for the
/// [`IntentStore::submit_batch`] path, on the submitter's task rather
/// than the commit thread). Kept as a module-private struct (not a
/// tuple) so the type signature stays inside the `type_complexity`
/// clippy budget.
struct FjallBatchedRecord {
    seq: PerspectiveSeq,
    idem: Option<IdempotencyKey>,
    seq_key: [u8; SEQ_KEY_LEN],
    value: Vec<u8>,
    intent: WriteIntent,
}

/// Pre-encode a batch of intents into [`FjallBatchedRecord`]s — the
/// CPU half of a durable put (proto encode + key encode). Dedup
/// classification deliberately does NOT happen here: it must run under
/// the `mutations` mutex (see [`StoreCore::commit_groups_locked`]); a
/// duplicate's pre-encoded bytes are simply discarded there.
fn encode_records(intents: Vec<WriteIntent>) -> Vec<FjallBatchedRecord> {
    intents
        .into_iter()
        .map(|intent| FjallBatchedRecord {
            seq: intent.perspective_seq,
            idem: intent.idempotency_key,
            seq_key: encode_seq_key(intent.perspective_seq),
            value: encode_value(&intent),
            intent,
        })
        .collect()
}

/// One pre-encoded submission awaiting the dedicated commit thread
/// (GH #228). `done` resolves AFTER the shared fjall commit that covers
/// this job's records — the submitter's await spans the true durability
/// point.
struct CommitJob {
    records: Vec<FjallBatchedRecord>,
    done: oneshot::Sender<Result<Vec<PutOutcome>, IntentError>>,
}

/// Bound on the commit thread's submission queue. Submissions are whole
/// flush batches (≤ `KISEKI_INTENT_FAN_BATCH_MAX` intents each), so 64
/// queued jobs is deep buffering already; past it, `submit_batch`'s
/// `send().await` parks the submitter until the thread drains a slot —
/// the backpressure is "wait", never an error.
const COMMIT_QUEUE_DEPTH: usize = 64;

/// GH #228 — the dedicated commit-thread loop. Parks on the channel,
/// then drains EVERYTHING available and commits the union as ONE fjall
/// batch + ONE WAL sync, completing every submitter's oneshot after the
/// shared commit. This is the cross-flush group commit: N concurrent
/// ~0.8–2 ms inline commits collapse into one amortised commit. (The
/// task-hop regression ledger says a bare channel hop loses — the hop
/// is only paid when the queue is non-empty or the store is contended,
/// i.e. exactly when there is something to batch WITH; see
/// `FjallIntentStore::submit_batch`'s inline fast path.)
///
/// Exits when the channel is closed AND drained (`blocking_recv`
/// returns `None` only then), so a dropping store never strands a
/// queued ack.
fn commit_thread_loop(core: &StoreCore, rx: &mut mpsc::Receiver<CommitJob>) {
    while let Some(first) = rx.blocking_recv() {
        let mut jobs = vec![first];
        while let Ok(more) = rx.try_recv() {
            jobs.push(more);
        }
        crate::intent_metrics::observe_commit_batch_size(jobs.len());
        let groups: Vec<Vec<FjallBatchedRecord>> = jobs
            .iter_mut()
            .map(|j| std::mem::take(&mut j.records))
            .collect();
        let result = {
            let _guard = core
                .mutations
                .lock()
                .lock_or_die("intent_store.fjall.mutations");
            core.commit_groups_locked(groups)
        };
        match result {
            Ok(outcomes) => {
                for (job, out) in jobs.into_iter().zip(outcomes) {
                    // A dropped receiver (submitter cancelled) is fine —
                    // the commit is durable either way.
                    let _ = job.done.send(Ok(out));
                }
            }
            Err(e) => {
                let msg = e.to_string();
                for job in jobs {
                    let _ = job.done.send(Err(IntentError::Fjall(msg.clone())));
                }
            }
        }
    }
}

/// The shared heart of [`FjallIntentStore`]: every field both the
/// public facade and the dedicated commit thread (GH #228) need. Split
/// out behind an `Arc` so the thread holds the store internals without
/// a reference cycle keeping the facade alive — the facade's `Drop`
/// closes the submission queue and the thread drains + exits.
struct StoreCore {
    db: Database,
    /// Rotating intent epochs (#267 item 0) — replaces the single
    /// `intents` keyspace whose ingest-then-delete churn caused the
    /// GH #266 fjall write stalls.
    epochs: Mutex<EpochSet>,
    idem_ks: Keyspace,
    /// Meta keyspace: format version, epoch list, incorporated
    /// watermark (#267 item 0).
    meta_ks: Keyspace,
    /// Per-write fsync vs buffered durability. Defaults to `true`
    /// (POSIX-immediate) so a freshly-opened store is durable until the
    /// runtime explicitly relaxes it for the group-commit perf path.
    sync_per_write: AtomicBool,
    /// Serializes the check-then-insert in the put paths and the
    /// read-then-delete in `prune` so they are atomic against each
    /// other — fjall has no transaction across a `get` and a later
    /// batch commit, so without this two concurrent same-
    /// `idempotency_key` puts could both miss the dedup pointer and
    /// both record (regressing O3 vs the mutex-atomic in-memory store).
    /// Both the synchronous facade methods AND the commit thread take
    /// this, so the two write paths are mutually atomic.
    mutations: Mutex<()>,
    /// W11 (2026-06-02): in-memory mirror of pending state — see
    /// [`PendingIndex`]. Updated AFTER successful fjall commits (under
    /// `mutations`), rebuilt from fjall on `open()`.
    pending_index: Mutex<PendingIndex>,
    /// Successful intent-record fjall commits (put / `put_batch` /
    /// `submit_batch`; prune-side commits are not counted) — the
    /// denominator of the GH #228 group-commit amortisation. Relaxed
    /// ordering: observability + test hook only.
    commits: AtomicU64,
}

impl StoreCore {
    /// Build a batch whose durability follows `sync_per_write`.
    /// Relaxed = `PersistMode::Buffer`, NOT `None`: `None` parks the
    /// committed bytes in fjall's user-space `BufWriter`, where a plain
    /// process crash loses an *acked* intent — beyond the I-L5 window.
    /// `Buffer` flushes to OS page cache, the durability point ADR-047
    /// rev-2 O4 approves for the quorum-intent ack floor (survives
    /// process crash; the periodic flusher bounds the power-loss
    /// window; `min_acks` replicas bound correlated loss).
    fn batch_for_write(&self) -> OwnedWriteBatch {
        let durability = if self.sync_per_write.load(Ordering::Relaxed) {
            PersistMode::SyncAll
        } else {
            PersistMode::Buffer
        };
        self.db.batch().durability(Some(durability))
    }

    /// GH #228 — classify + commit one or more pre-encoded record
    /// groups as ONE fjall batch + ONE commit, returning per-group
    /// outcomes in group order (one [`PutOutcome`] per record, record
    /// order). The single-group call is the synchronous `put` /
    /// `put_batch` path and the `submit_batch` inline fast path; the
    /// multi-group call is the commit thread's drain cycle — the
    /// cross-flush group commit that amortises the WAL sync across
    /// every concurrently-submitted flush.
    ///
    /// Caller MUST hold the `mutations` mutex — the dedup
    /// check-then-insert below is only atomic under it.
    fn commit_groups_locked(
        &self,
        groups: Vec<Vec<FjallBatchedRecord>>,
    ) -> Result<Vec<Vec<PutOutcome>>, IntentError> {
        // Pass 1 (under the index lock): classify Recorded vs Duplicate
        // against the committed mirror PLUS the idem keys claimed
        // earlier in this same call — two same-key submissions drained
        // into one cycle must dedup against each other (ADR-047 §5 /
        // O3), not both record.
        let mut per_group: Vec<Vec<PutOutcome>> = Vec::with_capacity(groups.len());
        let mut to_record: Vec<FjallBatchedRecord> = Vec::new();
        {
            let idx = self
                .pending_index
                .lock()
                .lock_or_die("intent_store.fjall.pending_index");
            let mut claimed: HashMap<IdempotencyKey, PerspectiveSeq> = HashMap::new();
            // The seqs of this call: a batch sent again can come to the same
            // cycle, and counted twice it would keep its epoch from being
            // dropped.
            let mut recording: HashMap<PerspectiveSeq, usize> = HashMap::new();
            for group in groups {
                let mut outcomes = Vec::with_capacity(group.len());
                for r in group {
                    // Same-seq re-put (election-recovery `restore_into`
                    // onto a store already holding the seq): treat as
                    // the documented overwrite-in-place — no second
                    // durable row, no live-counter bump, no epoch-tag
                    // rewrite (adversary finding 2: the double insert
                    // pinned BOTH epochs undroppable).
                    if let Some((held, _)) = idx.by_seq.get(&r.seq) {
                        outcomes.push(held.held_for(&r.intent));
                        continue;
                    }
                    if let Some(&at) = recording.get(&r.seq) {
                        outcomes.push(to_record[at].intent.held_for(&r.intent));
                        continue;
                    }
                    if let Some(key) = r.idem {
                        if let Some(&existing) = idx.by_idem.get(&key).or_else(|| claimed.get(&key))
                        {
                            outcomes.push(PutOutcome::Duplicate(existing));
                            continue;
                        }
                        claimed.insert(key, r.seq);
                    }
                    outcomes.push(PutOutcome::Recorded);
                    recording.insert(r.seq, to_record.len());
                    to_record.push(r);
                }
                per_group.push(outcomes);
            }
        }
        if to_record.is_empty() {
            return Ok(per_group);
        }

        // Pass 2: ONE batch carrying every Recorded intent + dedup
        // pointer across every group, into the ACTIVE epoch keyspace
        // (#267 item 0). fjall commits the whole batch atomically — a
        // crash never leaves a dedup pointer without its intent (or
        // vice-versa).
        let (active_ks, active_no, wm_lowered) = {
            let ep = self.epochs.lock().lock_or_die("intent_store.fjall.epochs");
            let min_key = to_record
                .iter()
                .map(|r| r.seq_key.as_slice())
                .min()
                .expect("to_record is non-empty");
            let lowered = if !ep.wm.is_empty() && min_key < ep.wm.as_slice() {
                Some(min_key.to_vec())
            } else {
                None
            };
            (ep.active.clone(), ep.active_no, lowered)
        };
        let mut batch = self.batch_for_write();
        for r in &to_record {
            batch.insert(&active_ks, r.seq_key.to_vec(), r.value.clone());
            if let Some(key) = r.idem {
                batch.insert(&self.idem_ks, key.to_vec(), r.seq_key.to_vec());
            }
        }
        if let Some(ref new_wm) = wm_lowered {
            // Adversary finding 1: a below-watermark intent rides in
            // the SAME atomic batch as the watermark regression, so
            // reopen can never skip an acked record.
            batch.insert(&self.meta_ks, META_WM_KEY.to_vec(), new_wm.clone());
        }
        batch.commit()?;
        self.commits.fetch_add(1, Ordering::Relaxed);

        // Pass 3: durable commit landed — update the mirror once.
        {
            let mut idx = self
                .pending_index
                .lock()
                .lock_or_die("intent_store.fjall.pending_index");
            let n = to_record.len() as u64;
            for r in to_record {
                if let Some(key) = r.idem {
                    idx.by_idem.insert(key, r.seq);
                }
                idx.insert(r.intent, active_no);
            }
            let mut ep = self.epochs.lock().lock_or_die("intent_store.fjall.epochs");
            *ep.live.entry(active_no).or_insert(0) += n;
            ep.active_inserts += n;
            if let Some(new_wm) = wm_lowered {
                ep.wm = new_wm;
            }
        }
        // Rotation failure must not fail an already-durable ack
        // (adversary finding 4b): log and retry on the next commit.
        if let Err(e) = self.maybe_rotate_epoch() {
            tracing::warn!(error = %e, "intent epoch rotation failed; retrying next commit");
        }
        Ok(per_group)
    }

    /// Seal the active epoch and open the next when the insert
    /// threshold is reached (#267 item 0). Caller MUST hold the
    /// `mutations` mutex. The durable epoch list commits BEFORE the
    /// swap so a crash never strands intents in an unlisted keyspace.
    fn maybe_rotate_epoch(&self) -> Result<(), IntentError> {
        let (rotate, next_no) = {
            let ep = self.epochs.lock().lock_or_die("intent_store.fjall.epochs");
            (ep.active_inserts >= ep.rotate_threshold, ep.active_no + 1)
        };
        if !rotate {
            return Ok(());
        }
        let next_ks = self
            .db
            .keyspace(&epoch_ks_name(next_no), KeyspaceCreateOptions::default)?;
        let list: Vec<u64> = {
            let ep = self.epochs.lock().lock_or_die("intent_store.fjall.epochs");
            let mut l: Vec<u64> = ep.sealed.iter().map(|(n, _)| *n).collect();
            l.push(ep.active_no);
            l.push(next_no);
            l
        };
        let mut batch = self.batch_for_write();
        batch.insert(
            &self.meta_ks,
            META_EPOCHS_KEY.to_vec(),
            encode_epoch_list(&list),
        );
        batch.commit()?;
        let mut ep = self.epochs.lock().lock_or_die("intent_store.fjall.epochs");
        let old_no = ep.active_no;
        let old_ks = std::mem::replace(&mut ep.active, next_ks);
        ep.sealed.push((old_no, old_ks));
        ep.active_no = next_no;
        ep.active_inserts = 0;
        Ok(())
    }

    /// Drop fully-incorporated sealed epochs (#267 item 0) and persist
    /// the shrunk epoch list. Caller MUST hold `mutations`. Whole-
    /// keyspace deletion is the ONLY space-reclamation path for intent
    /// records — no per-record tombstones exist anywhere.
    fn gc_epochs_locked(&self) -> Result<(), IntentError> {
        let dead: Vec<(u64, Keyspace)> = {
            let mut ep = self.epochs.lock().lock_or_die("intent_store.fjall.epochs");
            let drained: Vec<(u64, Keyspace)> = std::mem::take(&mut ep.sealed);
            let mut dead = Vec::new();
            let mut keep = Vec::new();
            for (no, ks) in drained {
                if ep.live.get(&no).copied().unwrap_or(0) == 0 {
                    dead.push((no, ks));
                } else {
                    keep.push((no, ks));
                }
            }
            ep.sealed = keep;
            for (no, _) in &dead {
                ep.live.remove(no);
            }
            dead
        };
        if dead.is_empty() {
            return Ok(());
        }
        for (_, ks) in &dead {
            self.db.delete_keyspace(ks.clone())?;
        }
        let list: Vec<u64> = {
            let ep = self.epochs.lock().lock_or_die("intent_store.fjall.epochs");
            let mut l: Vec<u64> = ep.sealed.iter().map(|(n, _)| *n).collect();
            l.push(ep.active_no);
            l
        };
        let mut batch = self.batch_for_write();
        batch.insert(
            &self.meta_ks,
            META_EPOCHS_KEY.to_vec(),
            encode_epoch_list(&list),
        );
        batch.commit()?;
        Ok(())
    }
}

/// Durable, fjall-backed [`IntentStore`] (ADR-047 phase 2).
///
/// Single-node durable store — NO quorum replication (that lands in a
/// later phase). Three keyspaces inside one fjall database:
///
/// - `intents` — 20-byte order-preserving seq-key → value frame.
/// - `idem`    — 16-byte idempotency key → the seq-key it first mapped
///   to (so dedup survives reopen, ADR-047 §5 / O3).
/// - `meta`    — `"format_version"` → `u32` BE (the F-4 guard).
///
/// `put` and `prune` commit across `intents` + `idem` in ONE fjall
/// `WriteBatch`, so a crash never leaves a dedup pointer without its
/// intent (or vice-versa). Durability per commit follows `sync_per_write`
/// exactly as `kiseki_chunk`'s `FjallMetaStore` does.
///
/// W11 (2026-06-02): an in-memory [`PendingIndex`] mirror serves the
/// hot-path reads (`pending`, `next_pending_seq`, `pending_len`, dedup
/// in `put`) so the supervisor tick doesn't drive the per-shard LSM
/// memtable for every snapshot entry. fjall remains the durable
/// authority; the mirror is rebuilt on `open()`.
pub struct FjallIntentStore {
    /// Shared internals — see [`StoreCore`]. Behind an `Arc` because the
    /// dedicated commit thread holds a clone.
    core: Arc<StoreCore>,
    /// Submission queue into the dedicated commit thread (GH #228).
    /// `Option` only so [`Drop`] can close the channel BEFORE joining
    /// the thread; it is `Some` for the store's entire usable life.
    commit_tx: Option<mpsc::Sender<CommitJob>>,
    /// The dedicated commit thread's join handle, taken by [`Drop`]
    /// (drain-then-exit: the closed queue is fully committed first).
    commit_thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for FjallIntentStore {
    /// Drain-then-exit (GH #228): close the submission queue, then join
    /// the commit thread. `blocking_recv` returns `None` only once the
    /// channel is closed AND empty, so every queued job is committed +
    /// acked before the thread exits — a dropping store never strands
    /// an ack.
    fn drop(&mut self) {
        drop(self.commit_tx.take());
        if let Some(handle) = self.commit_thread.take() {
            if handle.join().is_err() {
                tracing::warn!("intent commit thread panicked during shutdown");
            }
        }
    }
}

impl FjallIntentStore {
    /// Open or create a durable intent store at `path` (a directory, the
    /// fjall keyspace layout).
    ///
    /// Seeds `meta["format_version"]` on a fresh store. On an existing
    /// store with a mismatched version, fails with [`IntentError::Codec`]
    /// (the F-4 forward-compat guard) rather than mis-reading.
    ///
    /// # Errors
    /// [`IntentError::Fjall`] on open / keyspace / seed I/O failure;
    /// [`IntentError::Codec`] if the persisted `format_version` is not
    /// [`FORMAT_VERSION`].
    pub fn open(path: &Path) -> Result<Self, IntentError> {
        Self::open_with_rotate(path, epoch_rotate_from_env())
    }

    /// [`Self::open`] with an explicit epoch-rotation threshold —
    /// tests use tiny thresholds to exercise rotation + drop.
    ///
    /// # Errors
    /// As [`Self::open`].
    #[allow(clippy::too_many_lines)]
    pub fn open_with_rotate(path: &Path, rotate_threshold: u64) -> Result<Self, IntentError> {
        let db = Database::builder(path).open()?;
        let idem_ks = db.keyspace(KS_IDEM, KeyspaceCreateOptions::default)?;
        let meta_ks = db.keyspace(KS_META, KeyspaceCreateOptions::default)?;

        if let Some(v) = meta_ks.get(META_FORMAT_VERSION_KEY)? {
            let arr: [u8; 4] = v
                .as_ref()
                .try_into()
                .map_err(|_| IntentError::Codec("format_version must be 4 bytes".to_string()))?;
            let found = u32::from_be_bytes(arr);
            if found != FORMAT_VERSION {
                return Err(IntentError::Codec(format!(
                    "unsupported intent format v{found} (this binary speaks v{FORMAT_VERSION})"
                )));
            }
        } else {
            // Fresh store: seed the version durably so the guard is armed
            // even if the process dies right after open.
            let mut batch = db.batch().durability(Some(PersistMode::SyncAll));
            batch.insert(
                &meta_ks,
                META_FORMAT_VERSION_KEY.to_vec(),
                FORMAT_VERSION.to_be_bytes().to_vec(),
            );
            batch.commit()?;
        }

        // #267 item 0: enumerate the durable epoch list (fresh store →
        // [0]) and the incorporated watermark, then rebuild the mirror
        // from every live epoch, SKIPPING already-incorporated entries
        // (key strictly below the watermark — durably present only
        // because reclamation is whole-epoch drop, never per-record
        // tombstones). An entry the watermark cannot cover (out-of-
        // order retire before a crash) re-delivers and dedups
        // downstream, per the ADR-047 idempotent-replay contract.
        let epoch_nos: Vec<u64> = if let Some(v) = meta_ks.get(META_EPOCHS_KEY)? {
            decode_epoch_list(v.as_ref())?
        } else {
            let mut batch = db.batch().durability(Some(PersistMode::SyncAll));
            batch.insert(&meta_ks, META_EPOCHS_KEY.to_vec(), encode_epoch_list(&[0]));
            batch.commit()?;
            vec![0]
        };
        let wm: Option<Vec<u8>> = meta_ks.get(META_WM_KEY)?.map(|v| v.as_ref().to_vec());
        let active_no = epoch_nos.iter().copied().max().unwrap_or(0);
        let mut index = PendingIndex::default();
        let mut live: HashMap<u64, u64> = HashMap::new();
        let mut sealed: Vec<(u64, Keyspace)> = Vec::new();
        let mut active: Option<Keyspace> = None;
        let mut active_inserts = 0u64;
        for no in &epoch_nos {
            let ks = db.keyspace(&epoch_ks_name(*no), KeyspaceCreateOptions::default)?;
            let mut kept = 0u64;
            let mut total = 0u64;
            for entry in ks.iter() {
                let (k, v) = entry.into_inner()?;
                total += 1;
                if let Some(ref w) = wm {
                    if k.as_ref() < w.as_slice() {
                        continue; // incorporated pre-crash; epoch drop pending
                    }
                }
                let seq = decode_seq_key(k.as_ref())?;
                let decoded = decode_value(v.as_ref())?;
                if let Some(idem) = decoded.idempotency_key {
                    index.by_idem.insert(idem, seq);
                }
                let intent = WriteIntent {
                    perspective_seq: seq,
                    idempotency_key: decoded.idempotency_key,
                    append: decoded.append,
                };
                index.insert(intent, *no);
                kept += 1;
            }
            live.insert(*no, kept);
            if *no == active_no {
                active_inserts = total;
                active = Some(ks);
            } else {
                sealed.push((*no, ks));
            }
        }
        let active =
            active.ok_or_else(|| IntentError::Codec("no active intent epoch".to_string()))?;

        let core = Arc::new(StoreCore {
            db,
            epochs: Mutex::new(EpochSet {
                active_no,
                active,
                active_inserts,
                sealed,
                live,
                rotate_threshold,
                wm: wm.clone().unwrap_or_default(),
            }),
            idem_ks,
            meta_ks,
            sync_per_write: AtomicBool::new(true),
            mutations: Mutex::new(()),
            pending_index: Mutex::new(index),
            commits: AtomicU64::new(0),
        });
        // Reclaim epochs fully incorporated before the last shutdown.
        {
            let _guard = core
                .mutations
                .lock()
                .lock_or_die("intent_store.fjall.mutations");
            core.gc_epochs_locked()?;
        }

        // GH #228 — the dedicated commit thread. One per store (= one
        // per shard); both hot call sites (the producer coalescer's
        // local put AND the inbound peer `intent_put` handler) share
        // this shard's store Arc, so their flushes group-commit here.
        let (commit_tx, mut commit_rx) = mpsc::channel(COMMIT_QUEUE_DEPTH);
        let thread_core = Arc::clone(&core);
        let commit_thread = std::thread::Builder::new()
            .name("kiseki-intent-commit".to_string())
            .spawn(move || commit_thread_loop(&thread_core, &mut commit_rx))
            .map_err(|e| IntentError::Fjall(format!("intent commit thread spawn: {e}")))?;

        Ok(Self {
            core,
            commit_tx: Some(commit_tx),
            commit_thread: Some(commit_thread),
        })
    }

    /// #267 item 0 — the shared retire core for `prune` / `remove_seq`
    /// / `remove_seqs`. NO per-record intent deletes: the durable
    /// commit carries only the released idem pointers plus the
    /// advanced incorporated watermark; intent bytes are reclaimed
    /// exclusively by whole-epoch drops. Caller MUST hold `mutations`.
    fn retire_locked(
        &self,
        work: &[(PerspectiveSeq, Option<IdempotencyKey>, u64)],
    ) -> Result<(), IntentError> {
        if work.is_empty() {
            return Ok(());
        }
        // Mirror first (under the index lock) so the new watermark is
        // derived from the post-removal lowest pending seq. Track
        // which idem pointers the mirror actually released — a key
        // re-claimed by a NEWER seq keeps its durable pointer.
        let mut released_idems: Vec<IdempotencyKey> = Vec::new();
        // Adversary finding 3: a duplicate seq in one call must not
        // double-decrement — count an epoch only when the mirror
        // ACTUALLY removed the entry, taking the tag from the removed
        // value (self-defending against any caller).
        let mut removed_epochs: Vec<u64> = Vec::new();
        let wm: Vec<u8> = {
            let mut idx = self
                .core
                .pending_index
                .lock()
                .lock_or_die("intent_store.fjall.pending_index");
            for (seq, idem, _) in work {
                if let Some(ep) = idx.remove(*seq) {
                    removed_epochs.push(ep);
                } else {
                    continue;
                }
                if let Some(k) = idem {
                    if idx.by_idem.get(k).copied() == Some(*seq) {
                        idx.by_idem.remove(k);
                        released_idems.push(*k);
                    }
                }
            }
            if let Some(lowest) = idx.by_seq.keys().next() {
                // Everything strictly below the lowest survivor is
                // incorporated (committer removals are prefix-
                // dominant; an out-of-order survivor correctly HOLDS
                // the watermark back).
                encode_seq_key(*lowest).to_vec()
            } else {
                // Index empty: everything up to and including the max
                // retired seq is incorporated — extend its key one
                // byte so the strictly-below comparison covers it.
                let max_seq = work
                    .iter()
                    .map(|(s, _, _)| *s)
                    .max()
                    .expect("work is non-empty");
                let mut k = encode_seq_key(max_seq).to_vec();
                k.push(0);
                k
            }
        };
        // Monotonic ON THE RETIRE PATH ONLY: the watermark never moves
        // backward here (an empty-index retire after out-of-order
        // history would otherwise resurrect more than necessary). The
        // COMMIT path may lower it (finding 1). Cache, not a meta read.
        let wm = {
            let ep = self
                .core
                .epochs
                .lock()
                .lock_or_die("intent_store.fjall.epochs");
            if !ep.wm.is_empty() && ep.wm.as_slice() >= wm.as_slice() {
                ep.wm.clone()
            } else {
                wm
            }
        };
        let mut batch = self.core.batch_for_write();
        for k in &released_idems {
            batch.remove(&self.core.idem_ks, k.to_vec());
        }
        batch.insert(&self.core.meta_ks, META_WM_KEY.to_vec(), wm.clone());
        batch.commit()?;

        // Live counters (actual removals only) + cache + reclamation.
        {
            let mut ep = self
                .core
                .epochs
                .lock()
                .lock_or_die("intent_store.fjall.epochs");
            for epoch_no in &removed_epochs {
                if let Some(c) = ep.live.get_mut(epoch_no) {
                    *c = c.saturating_sub(1);
                }
            }
            ep.wm = wm;
        }
        self.core.gc_epochs_locked()
    }

    /// Toggle inline-fsync vs buffered durability. Defaults to `true`.
    /// Mirrors `kiseki_chunk`'s `FjallMetaStore::set_sync_per_write`.
    pub fn set_sync_per_write(&self, enabled: bool) {
        self.core.sync_per_write.store(enabled, Ordering::Relaxed);
    }

    /// Force an fsync of the WAL. Used by the runtime's periodic flusher
    /// when `sync_per_write` is relaxed.
    ///
    /// # Errors
    /// [`IntentError::Fjall`] if the persist call fails.
    pub fn flush(&self) -> Result<(), IntentError> {
        self.core.db.persist(PersistMode::SyncAll)?;
        Ok(())
    }

    /// Number of successful intent-record fjall commits so far (put /
    /// `put_batch` / `submit_batch`; prune-side commits not counted) —
    /// the denominator of the GH #228 group-commit amortisation.
    /// Observability + test hook: the commit-thread tests assert N
    /// concurrent submissions collapse into a few commits.
    #[must_use]
    pub fn commit_count(&self) -> u64 {
        self.core.commits.load(Ordering::Relaxed)
    }
}

impl IntentStore for FjallIntentStore {
    fn put(&self, intent: WriteIntent) -> Result<PutOutcome, IntentError> {
        // One-element batch through the same classify+commit core as
        // `put_batch` — single source of truth for the dedup-then-commit
        // atomicity (`mutations` held across both).
        self.put_batch(vec![intent])?
            .pop()
            .ok_or_else(|| IntentError::Codec("put_batch yielded no outcome".to_string()))
    }

    fn put_batch(&self, intents: Vec<WriteIntent>) -> Result<Vec<PutOutcome>, IntentError> {
        // W12 (2026-06-02): batched durable record — one `mutations`
        // mutex + one fjall batch + one WAL sync per call.
        //
        // GH #228: this is the SYNCHRONOUS direct path (recovery
        // restores, supervisor helpers, tests). The two async hot sites
        // (producer coalescer + inbound `intent_put` handler) use
        // `submit_batch` instead and group-commit on the dedicated
        // thread. Both paths serialize on `mutations`, so they are
        // mutually atomic.
        if intents.is_empty() {
            return Ok(Vec::new());
        }
        let records = encode_records(intents);
        let _guard = self
            .core
            .mutations
            .lock()
            .lock_or_die("intent_store.fjall.mutations");
        Ok(self
            .core
            .commit_groups_locked(vec![records])?
            .pop()
            .unwrap_or_default())
    }

    fn submit_batch(
        &self,
        intents: Vec<WriteIntent>,
    ) -> BoxFuture<'_, Result<Vec<PutOutcome>, IntentError>> {
        Box::pin(async move {
            if intents.is_empty() {
                return Ok(Vec::new());
            }
            // Pre-encode on the submitter's task — the commit thread
            // only classifies + commits.
            let records = encode_records(intents);
            let Some(tx) = self.commit_tx.as_ref() else {
                // Unreachable in practice (`commit_tx` is `Some` until
                // Drop, and Drop requires no outstanding borrows), but
                // refuse loudly rather than panic.
                return Err(IntentError::Fjall(
                    "intent commit thread is shut down".to_string(),
                ));
            };
            // Inline fast path: empty queue AND uncontended store →
            // commit here, with no channel hop and no thread wake. The
            // task-hop regression ledger (client mpsc-writer −45 %,
            // L1/L3) says a bare hop loses; the queue path below is
            // only taken when there is something to batch WITH (queued
            // jobs, or a concurrent committer holding `mutations`).
            if tx.capacity() == tx.max_capacity() {
                if let Ok(_guard) = self.core.mutations.try_lock() {
                    crate::intent_metrics::observe_commit_batch_size(1);
                    return Ok(self
                        .core
                        .commit_groups_locked(vec![records])?
                        .pop()
                        .unwrap_or_default());
                }
            }
            let (done_tx, done_rx) = oneshot::channel();
            // Bounded queue: `send().await` IS the backpressure — it
            // parks until the thread drains a slot; it never errors on
            // a full queue.
            tx.send(CommitJob {
                records,
                done: done_tx,
            })
            .await
            .map_err(|_| IntentError::Fjall("intent commit thread is shut down".to_string()))?;
            done_rx.await.map_err(|_| {
                IntentError::Fjall("intent commit thread dropped the ack".to_string())
            })?
        })
    }

    fn pending(&self) -> Result<Vec<WriteIntent>, IntentError> {
        // W11: pure memory read. BTreeMap iterates ascending by seq, which
        // matches the IntentStore::pending contract.
        let idx = self
            .core
            .pending_index
            .lock()
            .lock_or_die("intent_store.fjall.pending_index");
        Ok(idx.by_seq.values().map(|(i, _)| i.clone()).collect())
    }

    fn pending_seqs(&self) -> Result<Vec<PerspectiveSeq>, IntentError> {
        let idx = &self.core.pending_index;
        let idx = idx.lock().lock_or_die("intent_store.fjall.pending_index");
        Ok(idx.by_seq.keys().copied().collect())
    }

    fn pending_about(&self, keys: &[[u8; 32]]) -> Result<Vec<WriteIntent>, IntentError> {
        // Every write asks this: not by a look at each intent, under the lock
        // that every acknowledgement needs.
        let idx = &self.core.pending_index;
        let idx = idx.lock().lock_or_die("intent_store.fjall.pending_index");
        let seqs = keys.iter().filter_map(|key| idx.by_key.get(key)).flatten();
        let held = seqs.filter_map(|seq| idx.by_seq.get(seq));
        Ok(held.map(|(intent, _)| intent.clone()).collect())
    }

    fn seqs_about(&self, keys: &[[u8; 32]]) -> Result<Vec<PerspectiveSeq>, IntentError> {
        let idx = &self.core.pending_index;
        let idx = idx.lock().lock_or_die("intent_store.fjall.pending_index");
        let seqs = keys.iter().filter_map(|key| idx.by_key.get(key)).flatten();
        Ok(seqs.copied().collect())
    }

    fn next_pending_seq(&self) -> Result<Option<PerspectiveSeq>, IntentError> {
        // W11: pure memory read — BTreeMap::keys().next() is the lowest.
        let idx = self
            .core
            .pending_index
            .lock()
            .lock_or_die("intent_store.fjall.pending_index");
        Ok(idx.by_seq.keys().next().copied())
    }

    fn last_pending_seq(&self) -> Result<Option<PerspectiveSeq>, IntentError> {
        // Pure memory read — the highest key.
        let idx = self
            .core
            .pending_index
            .lock()
            .lock_or_die("intent_store.fjall.pending_index");
        Ok(idx.by_seq.keys().next_back().copied())
    }

    fn prune(&self, up_to: PerspectiveSeq) -> Result<(), IntentError> {
        // Serialize against `put` (and concurrent prunes) so the
        // intent/dedup-pointer pair is mutated atomically.
        let _guard = self
            .core
            .mutations
            .lock()
            .lock_or_die("intent_store.fjall.mutations");
        // W11: walk the in-memory mirror's `..=up_to` range. #267
        // item 0: routes through the retire core — no per-record
        // intent deletes; reclamation is whole-epoch drop.
        let work: Vec<(PerspectiveSeq, Option<IdempotencyKey>, u64)> = {
            let idx = self
                .core
                .pending_index
                .lock()
                .lock_or_die("intent_store.fjall.pending_index");
            idx.by_seq
                .range(..=up_to)
                .map(|(s, (intent, ep))| (*s, intent.idempotency_key, *ep))
                .collect()
        };
        self.retire_locked(&work)
    }

    fn remove_seq(&self, seq: PerspectiveSeq) -> Result<(), IntentError> {
        // PART 8 §T — per-seq prune. Same atomicity contract as `prune`:
        // intent row + dedup pointer commit in one batch.
        let _guard = self
            .core
            .mutations
            .lock()
            .lock_or_die("intent_store.fjall.mutations");
        // W11: look up via the in-memory mirror. Absent → no-op without
        // touching fjall. #267 item 0: routes through the retire core.
        let work: Vec<(PerspectiveSeq, Option<IdempotencyKey>, u64)> = {
            let idx = self
                .core
                .pending_index
                .lock()
                .lock_or_die("intent_store.fjall.pending_index");
            match idx.by_seq.get(&seq) {
                Some((intent, ep)) => vec![(seq, intent.idempotency_key, *ep)],
                None => return Ok(()),
            }
        };
        self.retire_locked(&work)
    }

    fn remove_seqs(&self, seqs: &[PerspectiveSeq]) -> Result<(), IntentError> {
        // W7 (2026-06-02): batched per-seq prune — one mutex + one batch
        // commit per supervisor tick. W11 (2026-06-02): consults the
        // in-memory mirror first so absent seqs (the common case)
        // are no-ops WITHOUT a fjall `get` per element.
        if seqs.is_empty() {
            return Ok(());
        }
        let _guard = self
            .core
            .mutations
            .lock()
            .lock_or_die("intent_store.fjall.mutations");

        // W11: filter against the mirror — present seqs proceed, absent
        // seqs are skipped at zero LSM cost. #267 item 0: routes
        // through the retire core.
        let work: Vec<(PerspectiveSeq, Option<IdempotencyKey>, u64)> = {
            let idx = self
                .core
                .pending_index
                .lock()
                .lock_or_die("intent_store.fjall.pending_index");
            seqs.iter()
                .filter_map(|&seq| {
                    idx.by_seq
                        .get(&seq)
                        .map(|(intent, ep)| (seq, intent.idempotency_key, *ep))
                })
                .collect()
        };
        self.retire_locked(&work)
    }

    fn pending_len(&self) -> Result<usize, IntentError> {
        // W11: pure memory read.
        let idx = self
            .core
            .pending_index
            .lock()
            .lock_or_die("intent_store.fjall.pending_index");
        Ok(idx.by_seq.len())
    }

    fn flush(&self) -> Result<(), IntentError> {
        Self::flush(self)
    }
}

/// A minimal intent at `physical_ms` (tests in sibling modules).
#[cfg(test)]
pub(crate) fn test_intent(physical_ms: u64) -> WriteIntent {
    tests::intent(tests::seq(physical_ms, 0, 1), None)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use kiseki_common::ids::{NodeId, OrgId, ShardId};
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, WallTime};

    use crate::delta::OperationType;
    use crate::traits::AppendDeltaRequest;

    pub(crate) fn seq(physical_ms: u64, logical: u32, node: u64) -> PerspectiveSeq {
        PerspectiveSeq(HybridLogicalClock {
            physical_ms,
            logical,
            node_id: NodeId(node),
        })
    }

    pub(crate) fn intent(s: PerspectiveSeq, key: Option<IdempotencyKey>) -> WriteIntent {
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

    /// I-V5: a client gets back exactly the sequence it was given, and a
    /// text this service did not produce is not one.
    #[test]
    fn a_perspective_sequence_survives_its_text_form() {
        let seq = PerspectiveSeq(HybridLogicalClock {
            physical_ms: u64::MAX,
            logical: 7,
            node_id: NodeId(3),
        });
        assert_eq!(seq.to_string().parse(), Ok(seq));
        for bad in [
            "", "1", "1.2", "1.2.3.4", "1.2.x", "-1.2.3", "1..3", " 1.2.3",
        ] {
            assert_eq!(
                bad.parse::<PerspectiveSeq>(),
                Err(NotAPerspectiveSeq),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn perspective_seq_total_order() {
        // (physical, logical, node) lexicographic — node_id is the final tie-break.
        assert!(seq(1, 0, 1) < seq(1, 0, 2));
        assert!(seq(1, 0, 2) < seq(1, 1, 1));
        assert!(seq(1, 9, 9) < seq(2, 0, 1));
        let mut v = vec![seq(2, 0, 1), seq(1, 1, 1), seq(1, 0, 2), seq(1, 0, 1)];
        v.sort();
        assert_eq!(
            v,
            vec![seq(1, 0, 1), seq(1, 0, 2), seq(1, 1, 1), seq(2, 0, 1)]
        );
    }

    #[test]
    fn put_records_and_pending_is_ordered() {
        let s = InMemIntentStore::new();
        // Insert out of order; pending() must come back ascending.
        assert_eq!(
            s.put(intent(seq(3, 0, 1), None)).unwrap(),
            PutOutcome::Recorded
        );
        assert_eq!(
            s.put(intent(seq(1, 0, 1), None)).unwrap(),
            PutOutcome::Recorded
        );
        assert_eq!(
            s.put(intent(seq(2, 0, 1), None)).unwrap(),
            PutOutcome::Recorded
        );
        let ordered: Vec<_> = s
            .pending()
            .unwrap()
            .iter()
            .map(|i| i.perspective_seq)
            .collect();
        assert_eq!(ordered, vec![seq(1, 0, 1), seq(2, 0, 1), seq(3, 0, 1)]);
        assert_eq!(s.next_pending_seq().unwrap(), Some(seq(1, 0, 1)));
        assert_eq!(s.pending_len().unwrap(), 3);
    }

    #[test]
    fn put_is_idempotent_on_key() {
        let s = InMemIntentStore::new();
        let key = [7u8; 16];
        assert_eq!(
            s.put(intent(seq(1, 0, 1), Some(key))).unwrap(),
            PutOutcome::Recorded
        );
        // Same key, re-ingressed on another node with a fresh (later) seq:
        // returns the ORIGINAL seq and does not add a second entry (O3).
        assert_eq!(
            s.put(intent(seq(5, 0, 2), Some(key))).unwrap(),
            PutOutcome::Duplicate(seq(1, 0, 1))
        );
        assert_eq!(s.pending_len().unwrap(), 1);
    }

    #[test]
    fn keyless_puts_are_never_deduped() {
        let s = InMemIntentStore::new();
        assert_eq!(
            s.put(intent(seq(1, 0, 1), None)).unwrap(),
            PutOutcome::Recorded
        );
        assert_eq!(
            s.put(intent(seq(2, 0, 1), None)).unwrap(),
            PutOutcome::Recorded
        );
        assert_eq!(s.pending_len().unwrap(), 2);
    }

    #[test]
    fn prune_drops_incorporated_inclusive() {
        let s = InMemIntentStore::new();
        let k2 = [2u8; 16];
        s.put(intent(seq(1, 0, 1), None)).unwrap();
        s.put(intent(seq(2, 0, 1), Some(k2))).unwrap();
        s.put(intent(seq(3, 0, 1), None)).unwrap();
        // Incorporated through seq(2,0,1) inclusive.
        s.prune(seq(2, 0, 1)).unwrap();
        let remaining: Vec<_> = s
            .pending()
            .unwrap()
            .iter()
            .map(|i| i.perspective_seq)
            .collect();
        assert_eq!(remaining, vec![seq(3, 0, 1)]);
        assert_eq!(s.next_pending_seq().unwrap(), Some(seq(3, 0, 1)));
        // The pruned key's dedup entry is gone, so its key can be reused.
        assert_eq!(
            s.put(intent(seq(4, 0, 1), Some(k2))).unwrap(),
            PutOutcome::Recorded
        );
        assert_eq!(s.pending_len().unwrap(), 2);
    }

    #[test]
    fn next_pending_seq_none_when_empty() {
        let s = InMemIntentStore::new();
        assert_eq!(s.next_pending_seq().unwrap(), None);
        assert_eq!(s.pending_len().unwrap(), 0);
    }

    // -- seq-key encoding (the order-preservation contract) --------------

    #[test]
    fn seq_key_round_trips() {
        for s in [
            seq(0, 0, 0),
            seq(1, 0, 1),
            seq(7, 9, 42),
            seq(u64::MAX, u32::MAX, u64::MAX),
        ] {
            assert_eq!(decode_seq_key(&encode_seq_key(s)).unwrap(), s);
        }
    }

    #[test]
    fn seq_key_byte_order_matches_perspective_ord() {
        // Byte-lexicographic order on the key MUST equal PerspectiveSeq Ord,
        // or the intents keyspace would not iterate ascending.
        let mut seqs = vec![
            seq(2, 0, 1),
            seq(1, 1, 1),
            seq(1, 0, 2),
            seq(1, 0, 1),
            seq(1, 9, 9),
        ];
        let mut keys: Vec<_> = seqs.iter().map(|s| encode_seq_key(*s)).collect();
        seqs.sort();
        keys.sort_unstable();
        let decoded: Vec<_> = keys.iter().map(|k| decode_seq_key(k).unwrap()).collect();
        assert_eq!(decoded, seqs);
    }

    #[test]
    fn decode_seq_key_rejects_wrong_width() {
        assert!(matches!(
            decode_seq_key(&[0u8; 19]),
            Err(IntentError::Codec(_))
        ));
    }

    // -- FjallIntentStore (the durable store) ----------------------------

    #[test]
    fn fjall_buffered_put_survives_flush_and_reopen() {
        // #212 group-commit ship form: relaxed durability commits at
        // PersistMode::Buffer (OS page cache — NOT fjall's user-space
        // BufWriter); an explicit flush (periodic flusher /
        // fsync_pending hook) makes the batch durable across reopen.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intents");
        {
            let s = FjallIntentStore::open(&path).unwrap();
            s.set_sync_per_write(false);
            assert_eq!(
                s.put(intent(seq(1, 0, 1), None)).unwrap(),
                PutOutcome::Recorded
            );
            assert_eq!(
                s.put_batch(vec![intent(seq(2, 0, 1), None), intent(seq(3, 0, 1), None)])
                    .unwrap(),
                vec![PutOutcome::Recorded, PutOutcome::Recorded]
            );
            IntentStore::flush(&s).unwrap();
        }
        let s = FjallIntentStore::open(&path).unwrap();
        assert_eq!(s.pending_len().unwrap(), 3);
        assert_eq!(s.next_pending_seq().unwrap(), Some(seq(1, 0, 1)));
    }

    #[test]
    fn fjall_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intents");
        {
            let s = FjallIntentStore::open(&path).unwrap();
            // Insert out of seq order; pending() must come back ascending.
            assert_eq!(
                s.put(intent(seq(3, 0, 1), None)).unwrap(),
                PutOutcome::Recorded
            );
            assert_eq!(
                s.put(intent(seq(1, 0, 1), None)).unwrap(),
                PutOutcome::Recorded
            );
            assert_eq!(
                s.put(intent(seq(2, 0, 1), None)).unwrap(),
                PutOutcome::Recorded
            );
            s.flush().unwrap();
        }
        let s = FjallIntentStore::open(&path).unwrap();
        let ordered: Vec<_> = s
            .pending()
            .unwrap()
            .iter()
            .map(|i| i.perspective_seq)
            .collect();
        assert_eq!(ordered, vec![seq(1, 0, 1), seq(2, 0, 1), seq(3, 0, 1)]);
        assert_eq!(s.next_pending_seq().unwrap(), Some(seq(1, 0, 1)));
        assert_eq!(s.pending_len().unwrap(), 3);
    }

    /// Local A/B for the intent-store write path. Three scenarios over a
    /// fresh `FjallIntentStore`, N intents each:
    ///   A. solo `put()`  — one fjall commit (fsync) per intent
    ///   B. `put_batch(B)` — one fjall commit (fsync) per B intents (S3)
    ///   C. solo `put()` with `sync_per_write=false` — no per-write fsync
    /// A vs C isolates the fsync cost; A vs B is exactly S3's lever (fewer
    /// fsyncs via fuller batches). This is the bottleneck the S2 finding
    /// identified — fjall serializes every commit on one journal mutex with
    /// the fsync under it — so the only way up is fewer fsyncs per intent.
    /// Prints throughput; run with `-- --ignored --nocapture`.
    #[test]
    #[ignore = "slow: local fjall commit-throughput A/B (fsync-bound), run explicitly"]
    fn bench_fjall_commit_throughput_solo_vs_batched() {
        use std::time::Instant;
        const N: u32 = 3000;
        const BATCH: usize = 64;

        // A: solo put() — N fsyncs.
        let dir_a = tempfile::tempdir().unwrap();
        let store_a = FjallIntentStore::open(&dir_a.path().join("a")).unwrap();
        let started = Instant::now();
        for i in 0..N {
            store_a.put(intent(seq(1, i, 1), None)).unwrap();
        }
        let solo = started.elapsed();

        // B: put_batch(BATCH) — N/BATCH fsyncs (S3).
        let dir_b = tempfile::tempdir().unwrap();
        let store_b = FjallIntentStore::open(&dir_b.path().join("b")).unwrap();
        let started = Instant::now();
        let mut next = 0u32;
        while next < N {
            let mut batch = Vec::with_capacity(BATCH);
            for _ in 0..BATCH {
                if next >= N {
                    break;
                }
                batch.push(intent(seq(2, next, 1), None));
                next += 1;
            }
            store_b.put_batch(batch).unwrap();
        }
        let batched = started.elapsed();

        // C: solo put() with buffered durability — no per-write fsync.
        let dir_c = tempfile::tempdir().unwrap();
        let store_c = FjallIntentStore::open(&dir_c.path().join("c")).unwrap();
        store_c.set_sync_per_write(false);
        let started = Instant::now();
        for i in 0..N {
            store_c.put(intent(seq(3, i, 1), None)).unwrap();
        }
        let buffered = started.elapsed();

        let ops = |dur: std::time::Duration| f64::from(N) / dur.as_secs_f64();
        eprintln!("\n=== FjallIntentStore commit-throughput A/B (N={N}, sync_per_write=true unless noted) ===");
        eprintln!(
            "A solo put()        {solo:>10.2?}  {:>9.0} intents/s  ({N} fsyncs)",
            ops(solo)
        );
        eprintln!(
            "B put_batch({BATCH})     {batched:>10.2?}  {:>9.0} intents/s  ({} fsyncs)  -> {:.1}x vs A",
            ops(batched),
            (N as usize).div_ceil(BATCH),
            ops(batched) / ops(solo)
        );
        eprintln!(
            "C solo, no-fsync    {buffered:>10.2?}  {:>9.0} intents/s  (0 fsyncs)   -> {:.1}x vs A (= the fsync tax)",
            ops(buffered),
            ops(buffered) / ops(solo)
        );
        eprintln!("S3 mechanism = move from A toward B by filling batches; the fsync floor (A) is what S1 alone cannot lift.\n");
    }

    /// ADR-059 D7: what is pending about a key, through all that changes it.
    #[test]
    fn what_is_pending_about_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallIntentStore::open(dir.path()).unwrap();
        let about = |ms, key| {
            let mut write = test_intent(ms);
            write.append.delta.hashed_key = [key; 32];
            write
        };
        let writes = [(1, 1), (2, 1), (3, 2), (4, 3), (5, 1)].map(|(ms, key)| about(ms, key));
        store.put_batch(writes.to_vec()).unwrap();
        let asked = |store: &FjallIntentStore, keys: &[u8]| {
            let keys: Vec<_> = keys.iter().map(|key| [*key; 32]).collect();
            let found = store.pending_about(&keys).unwrap();
            assert_eq!(found.len(), store.view_about(&keys).unwrap().pending.len());
            let seqs: Vec<_> = found.iter().map(|i| i.perspective_seq).collect();
            assert_eq!(seqs, store.seqs_about(&keys).unwrap());
            let mut at: Vec<_> = found
                .iter()
                .map(|i| i.perspective_seq.0.physical_ms)
                .collect();
            at.sort_unstable();
            at
        };
        assert_eq!(asked(&store, &[1, 3, 9]), [1, 2, 4, 5]);
        store.prune(writes[0].perspective_seq).unwrap();
        store.remove_seq(writes[2].perspective_seq).unwrap();
        assert_eq!(asked(&store, &[1, 2, 9]), [2, 5]);
        // A start may bring back one that left before an older one did.
        drop(store);
        let store = FjallIntentStore::open(dir.path()).unwrap();
        assert_eq!(asked(&store, &[1]), [2, 5]);
        let left: Vec<_> = writes.iter().map(|w| w.perspective_seq).collect();
        store.remove_seqs(&left).unwrap();
        assert_eq!(asked(&store, &[1, 2, 3]), [0; 0]);
        let index = store.core.pending_index.lock().unwrap();
        assert!(index.by_key.is_empty(), "keys of what is gone are kept");
    }

    #[test]
    fn fjall_prune_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intents");
        let k2 = [2u8; 16];
        {
            let s = FjallIntentStore::open(&path).unwrap();
            s.put(intent(seq(1, 0, 1), None)).unwrap();
            s.put(intent(seq(2, 0, 1), Some(k2))).unwrap();
            s.put(intent(seq(3, 0, 1), None)).unwrap();
            s.prune(seq(2, 0, 1)).unwrap();
            s.flush().unwrap();
        }
        let s = FjallIntentStore::open(&path).unwrap();
        let remaining: Vec<_> = s
            .pending()
            .unwrap()
            .iter()
            .map(|i| i.perspective_seq)
            .collect();
        assert_eq!(remaining, vec![seq(3, 0, 1)]);
        assert_eq!(s.next_pending_seq().unwrap(), Some(seq(3, 0, 1)));
        assert_eq!(s.pending_len().unwrap(), 1);
        // The pruned key's dedup pointer was removed in the same batch, so
        // the key is reusable after reopen.
        assert_eq!(
            s.put(intent(seq(4, 0, 1), Some(k2))).unwrap(),
            PutOutcome::Recorded
        );
        assert_eq!(s.pending_len().unwrap(), 2);
    }

    #[test]
    fn fjall_idempotent_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intents");
        let key = [7u8; 16];
        {
            let s = FjallIntentStore::open(&path).unwrap();
            assert_eq!(
                s.put(intent(seq(1, 0, 1), Some(key))).unwrap(),
                PutOutcome::Recorded
            );
            // Re-ingress on another node with a later seq — returns the
            // ORIGINAL seq, writes nothing.
            assert_eq!(
                s.put(intent(seq(5, 0, 2), Some(key))).unwrap(),
                PutOutcome::Duplicate(seq(1, 0, 1))
            );
            assert_eq!(s.pending_len().unwrap(), 1);
            s.flush().unwrap();
        }
        // The dedup pointer is persisted: still 1 pending, still dedups.
        let s = FjallIntentStore::open(&path).unwrap();
        assert_eq!(s.pending_len().unwrap(), 1);
        assert_eq!(
            s.put(intent(seq(9, 0, 3), Some(key))).unwrap(),
            PutOutcome::Duplicate(seq(1, 0, 1))
        );
        assert_eq!(s.pending_len().unwrap(), 1);
    }

    #[test]
    fn fjall_iter_is_ordered() {
        let dir = tempfile::tempdir().unwrap();
        let s = FjallIntentStore::open(&dir.path().join("intents")).unwrap();
        // Insert deliberately out of seq order across all three HLC fields.
        for x in [
            seq(2, 0, 1),
            seq(1, 1, 1),
            seq(1, 0, 2),
            seq(1, 0, 1),
            seq(1, 9, 9),
        ] {
            s.put(intent(x, None)).unwrap();
        }
        let ordered: Vec<_> = s
            .pending()
            .unwrap()
            .iter()
            .map(|i| i.perspective_seq)
            .collect();
        assert_eq!(
            ordered,
            vec![
                seq(1, 0, 1),
                seq(1, 0, 2),
                seq(1, 1, 1),
                seq(1, 9, 9),
                seq(2, 0, 1)
            ]
        );
    }

    #[test]
    fn fjall_format_version_mismatch_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intents");
        // First open seeds format_version = 1.
        {
            let s = FjallIntentStore::open(&path).unwrap();
            s.put(intent(seq(1, 0, 1), None)).unwrap();
            s.flush().unwrap();
        }
        // Stomp a bogus version directly into the meta keyspace, then drop.
        {
            let db = Database::builder(&path).open().unwrap();
            let meta_ks = db
                .keyspace(KS_META, KeyspaceCreateOptions::default)
                .unwrap();
            let mut batch = db.batch().durability(Some(PersistMode::SyncAll));
            batch.insert(
                &meta_ks,
                META_FORMAT_VERSION_KEY.to_vec(),
                999u32.to_be_bytes().to_vec(),
            );
            batch.commit().unwrap();
            db.persist(PersistMode::SyncAll).unwrap();
        }
        // Reopen must reject the unsupported format. (`FjallIntentStore`
        // is not `Debug` — fjall handles aren't — so match on the Result
        // rather than `unwrap_err`.)
        match FjallIntentStore::open(&path) {
            Err(IntentError::Codec(_)) => {}
            Err(other) => panic!("expected Codec, got {other:?}"),
            Ok(_) => panic!("expected open to reject bogus format_version"),
        }
    }

    /// W7 (2026-06-02): `remove_seqs` must match per-call `remove_seq` on
    /// both stores — identical pending-set, identical dedup-pointer state,
    /// missing seqs are idempotent.
    #[test]
    fn remove_seqs_matches_per_call_remove_seq() {
        for store_kind in &["inmem", "fjall"] {
            let dir = tempfile::tempdir().unwrap();
            let store: std::sync::Arc<dyn IntentStore> = match *store_kind {
                "inmem" => std::sync::Arc::new(InMemIntentStore::new()),
                "fjall" => std::sync::Arc::new(
                    FjallIntentStore::open(&dir.path().join("intents")).unwrap(),
                ),
                _ => unreachable!(),
            };
            // 8 intents, half keyed, half not.
            let s1 = seq(1, 0, 1);
            let s2 = seq(1, 1, 1);
            let s3 = seq(1, 2, 1);
            let s4 = seq(1, 3, 1);
            let s5 = seq(1, 4, 1);
            let s6 = seq(1, 5, 1);
            let s7 = seq(1, 6, 1);
            let s8 = seq(1, 7, 1);
            store.put(intent(s1, Some([1; 16]))).unwrap();
            store.put(intent(s2, None)).unwrap();
            store.put(intent(s3, Some([3; 16]))).unwrap();
            store.put(intent(s4, None)).unwrap();
            store.put(intent(s5, Some([5; 16]))).unwrap();
            store.put(intent(s6, None)).unwrap();
            store.put(intent(s7, Some([7; 16]))).unwrap();
            store.put(intent(s8, None)).unwrap();
            assert_eq!(store.pending_len().unwrap(), 8, "store={store_kind}");
            // Batch-remove 4 of them, including one missing seq (s8 IS
            // present, but include a definitely-absent seq too).
            let missing = seq(99, 0, 1);
            store
                .remove_seqs(&[s1, s3, s4, missing, s8])
                .expect("batch remove succeeds");
            assert_eq!(
                store.pending_len().unwrap(),
                4,
                "store={store_kind}: 4 of 8 removed (missing seq idempotent)"
            );
            // Re-adding a keyed seq that was removed must NOT duplicate
            // (its dedup pointer was dropped).
            let outcome = store.put(intent(seq(2, 0, 1), Some([1; 16]))).unwrap();
            assert!(
                matches!(outcome, PutOutcome::Recorded),
                "store={store_kind}: dropped dedup pointer must allow re-put"
            );
            // Empty batch is a no-op.
            store.remove_seqs(&[]).unwrap();
        }
    }

    /// W11 (2026-06-02): the in-memory mirror MUST be rebuilt from the
    /// durable keyspace on reopen, including the idem dedup pointer.
    #[test]
    fn late_lower_seq_survives_reopen_below_watermark() {
        // Adversary finding 1 (Critical): a put with a seq BELOW the
        // durable watermark (multi-ingress HLC reorder / election
        // restore) must lower the watermark atomically with the
        // insert — otherwise the acked intent is silently skipped on
        // reopen. Fails on the pre-fix build.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intents");
        let store = FjallIntentStore::open(&path).unwrap();
        let s1 = seq(1, 0, 1);
        let s2 = seq(1, 1, 1);
        store.put(intent(s2, None)).unwrap();
        store.remove_seq(s2).unwrap(); // index empty → wm past s2
        store.put(intent(s1, None)).unwrap(); // LOWER than the wm
        drop(store);
        let store = FjallIntentStore::open(&path).unwrap();
        assert_eq!(
            store.next_pending_seq().unwrap(),
            Some(s1),
            "acked below-watermark intent must survive reopen"
        );
        // Lowering the watermark also resurrects the already-retired
        // s2 (its record outlives retire until the epoch drops) — the
        // safe direction: resurrection re-incorporates idempotently,
        // skipping never does.
        assert_eq!(store.pending_len().unwrap(), 2);
    }

    #[test]
    fn duplicate_seqs_in_one_remove_call_do_not_double_decrement() {
        // Adversary finding 3: remove_seqs(&[s, s]) double-decremented
        // the epoch's live counter, dropping a sealed epoch that still
        // held an acked intent.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intents");
        let store = FjallIntentStore::open_with_rotate(&path, 2).unwrap();
        let s1 = seq(1, 0, 1);
        let s2 = seq(1, 1, 1);
        store.put(intent(s1, None)).unwrap();
        store.put(intent(s2, None)).unwrap(); // seals epoch 0 = {s1, s2}
        store.put(intent(seq(1, 2, 1), None)).unwrap(); // epoch 1 active
        store.remove_seqs(&[s1, s1]).unwrap();
        // s2 must still be durable: epoch 0 must NOT have dropped.
        drop(store);
        let store = FjallIntentStore::open_with_rotate(&path, 2).unwrap();
        let p = store.pending().unwrap();
        assert!(
            p.iter().any(|i| i.perspective_seq == s2),
            "epoch holding a live intent was dropped after duplicate retire"
        );
    }

    #[test]
    fn same_seq_reput_keeps_epochs_droppable() {
        // Adversary finding 2: election-recovery restore re-puts an
        // existing seq; the overwrite must not double-insert or corrupt
        // live counters — full retire must still drop every epoch.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intents");
        let store = FjallIntentStore::open_with_rotate(&path, 2).unwrap();
        let s1 = seq(1, 0, 1);
        let s2 = seq(1, 1, 1);
        store.put(intent(s1, None)).unwrap();
        store.put(intent(s2, None)).unwrap(); // epoch 0 sealed
        store.put(intent(s1, None)).unwrap(); // restore-style re-put
        assert_eq!(store.pending_len().unwrap(), 2);
        store.remove_seqs(&[s1, s2]).unwrap();
        assert_eq!(store.pending_len().unwrap(), 0);
        drop(store);
        let store = FjallIntentStore::open_with_rotate(&path, 2).unwrap();
        assert_eq!(
            store.pending_len().unwrap(),
            0,
            "re-put row resurrected — overwrite contract violated"
        );
    }

    #[test]
    fn keyed_out_of_order_retiree_resurrects_with_dedup() {
        // Pins the resurrection semantics for KEYED intents: the
        // retired-out-of-order intent comes back on reopen and its
        // idem dedup works again (Duplicate against the resurrected
        // seq), per the ADR-047 replay contract.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intents");
        let key = [9u8; 16];
        let s1 = seq(1, 0, 1);
        let s2 = seq(1, 1, 1);
        {
            let store = FjallIntentStore::open(&path).unwrap();
            store.put(intent(s1, None)).unwrap();
            store.put(intent(s2, Some(key))).unwrap();
            store.remove_seq(s2).unwrap(); // out of order: s1 survives
        }
        let store = FjallIntentStore::open(&path).unwrap();
        assert_eq!(store.pending_len().unwrap(), 2, "keyed retiree resurrects");
        assert!(matches!(
            store.put(intent(seq(2, 0, 1), Some(key))).unwrap(),
            PutOutcome::Duplicate(s) if s == s2
        ));
    }

    #[test]
    fn epoch_rotation_drops_fully_incorporated_keyspaces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intents");
        let store = FjallIntentStore::open_with_rotate(&path, 4).unwrap();
        // 10 intents at threshold 4 → epochs 0..2 sealed along the way.
        let seqs: Vec<PerspectiveSeq> = (0..10u32).map(|i| seq(1, i, 1)).collect();
        for &sq in &seqs {
            store.put(intent(sq, None)).unwrap();
        }
        assert_eq!(store.pending_len().unwrap(), 10);
        // Retire the first 8 (prefix order — the committer shape):
        // epochs 0 and 1 (4 intents each) become fully incorporated
        // and must be DROPPED; their data must stay invisible.
        store.remove_seqs(&seqs[..8]).unwrap();
        assert_eq!(store.pending_len().unwrap(), 2);
        // Reopen: only the surviving tail comes back (watermark +
        // dropped epochs); nothing resurrects.
        drop(store);
        let store = FjallIntentStore::open_with_rotate(&path, 4).unwrap();
        assert_eq!(store.pending_len().unwrap(), 2);
        let p = store.pending().unwrap();
        assert_eq!(p[0].perspective_seq, seqs[8]);
        assert_eq!(p[1].perspective_seq, seqs[9]);
        // Retire the rest; reopen is empty.
        store.remove_seqs(&seqs[8..]).unwrap();
        drop(store);
        let store = FjallIntentStore::open_with_rotate(&path, 4).unwrap();
        assert_eq!(store.pending_len().unwrap(), 0);
    }

    #[test]
    fn epoch_watermark_skips_incorporated_on_reopen_without_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intents");
        let store = FjallIntentStore::open(&path).unwrap();
        let s1 = seq(1, 0, 1);
        let s2 = seq(1, 1, 1);
        store.put(intent(s1, None)).unwrap();
        store.put(intent(s2, None)).unwrap();
        // Prefix retire: watermark advances past s1 even though the
        // active epoch (holding both records durably) is never
        // dropped — reopen must NOT resurrect s1.
        store.remove_seq(s1).unwrap();
        drop(store);
        let store = FjallIntentStore::open(&path).unwrap();
        assert_eq!(store.pending_len().unwrap(), 1);
        assert_eq!(store.next_pending_seq().unwrap(), Some(s2));
    }

    #[test]
    fn fjall_pending_index_rebuilds_from_disk_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intents");

        // First open: insert a keyed + an unkeyed intent, remove the
        // unkeyed one, prune nothing — durable state has 1 keyed intent.
        {
            let store = FjallIntentStore::open(&path).unwrap();
            let s1 = seq(1, 0, 1);
            let s2 = seq(1, 1, 1);
            let key = [7u8; 16];
            store.put(intent(s1, Some(key))).unwrap();
            store.put(intent(s2, None)).unwrap();
            store.remove_seq(s2).unwrap();
            assert_eq!(store.pending_len().unwrap(), 1);
            // Duplicate put dedups via the in-memory idem index.
            assert!(matches!(
                store.put(intent(seq(2, 0, 1), Some(key))).unwrap(),
                PutOutcome::Duplicate(s) if s == s1
            ));
        }

        // Reopen: index rebuild scans the epoch keyspaces. #267 item 0
        // CONTRACT CHANGE: s2 was retired OUT OF ORDER (s1 < s2 still
        // pending), so the incorporated watermark could not advance
        // past it — s2 RESURRECTS on reopen and will re-incorporate
        // idempotently downstream (ADR-047 replay contract). The
        // durable idem state still reflects exactly what was released.
        let store = FjallIntentStore::open(&path).unwrap();
        let s1 = seq(1, 0, 1);
        let s2 = seq(1, 1, 1);
        let key = [7u8; 16];
        assert_eq!(
            store.pending_len().unwrap(),
            2,
            "out-of-order retiree resurrects on reopen (epoch-store contract)"
        );
        let p = store.pending().unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].perspective_seq, s1);
        assert_eq!(p[1].perspective_seq, s2);
        assert_eq!(store.next_pending_seq().unwrap(), Some(s1));
        // Re-retire the resurrected tail so the rest of the test sees
        // the same world as before the reopen.
        store.remove_seq(s2).unwrap();
        assert_eq!(store.pending_len().unwrap(), 1);
        // Dedup pointer survived the reopen via the durable idem keyspace
        // (which the index rebuilt from).
        assert!(matches!(
            store.put(intent(seq(3, 0, 1), Some(key))).unwrap(),
            PutOutcome::Duplicate(s) if s == s1
        ));
        // Removing the surviving intent clears the idem index too.
        store.remove_seq(s1).unwrap();
        assert_eq!(store.pending_len().unwrap(), 0);
        // Same idem key is now reusable.
        assert!(matches!(
            store.put(intent(seq(4, 0, 1), Some(key))).unwrap(),
            PutOutcome::Recorded
        ));
    }

    #[test]
    fn fjall_put_is_atomic_under_concurrency() {
        // Gate-1 O3 / F-P2-1 regression guard: N threads racing the SAME
        // idempotency_key (distinct seqs) must yield exactly one Recorded;
        // the rest Duplicate; exactly one intent persisted. Without the
        // mutation guard the check-then-insert races and two could record.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intents");
        let store = std::sync::Arc::new(FjallIntentStore::open(&path).unwrap());
        let key = [9u8; 16];
        let handles: Vec<_> = (0..16u64)
            .map(|n| {
                let s = std::sync::Arc::clone(&store);
                // Distinct seq per thread, same idempotency key.
                std::thread::spawn(move || s.put(intent(seq(1, 0, n + 1), Some(key))).unwrap())
            })
            .collect();
        let outcomes: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let recorded = outcomes
            .iter()
            .filter(|o| **o == PutOutcome::Recorded)
            .count();
        let duplicate = outcomes
            .iter()
            .filter(|o| matches!(o, PutOutcome::Duplicate(_)))
            .count();
        assert_eq!(recorded, 1, "exactly one writer records");
        assert_eq!(duplicate, 15, "the rest dedup to the first");
        assert_eq!(store.pending_len().unwrap(), 1, "one intent persisted");
    }

    /// PART 8 §T — the supervisor's per-intent prune model.
    ///
    /// Simulates the supervisor: snapshot a set of "applied" perspective-seqs
    /// (what the SM has settled), then call `remove_seq` for each
    /// seq in the snapshot. Exactly those intents are removed; the rest stay
    /// — so an un-incorporated intent never falls victim to a global floor.
    #[test]
    fn supervisor_per_intent_prune_removes_only_incorporated() {
        let store = InMemIntentStore::new();
        let s1 = seq(1, 0, 1);
        let s2 = seq(2, 0, 1);
        let s3 = seq(3, 0, 1);
        let s4 = seq(4, 0, 1);
        let s5 = seq(5, 0, 1);
        for s in [s1, s2, s3, s4, s5] {
            store.put(intent(s, None)).unwrap();
        }
        assert_eq!(store.pending_len().unwrap(), 5);

        // What the SM has settled — 3 of the 5 seqs.
        let recent: std::collections::HashSet<HybridLogicalClock> =
            [s1.0, s3.0, s5.0].into_iter().collect();

        // Supervisor walks the snapshot, calling remove_seq per item.
        for seq in &recent {
            store.remove_seq(PerspectiveSeq(*seq)).unwrap();
        }

        let remaining: Vec<PerspectiveSeq> = store
            .pending()
            .unwrap()
            .into_iter()
            .map(|i| i.perspective_seq)
            .collect();
        assert_eq!(
            remaining,
            vec![s2, s4],
            "only the two un-incorporated seqs remain",
        );
    }

    /// PART 8 — `remove_seq` is idempotent on a missing seq.
    #[test]
    fn remove_seq_idempotent_when_absent() {
        let store = InMemIntentStore::new();
        store.put(intent(seq(1, 0, 1), None)).unwrap();
        // Remove a seq that doesn't exist: no-op.
        store.remove_seq(seq(99, 0, 1)).unwrap();
        assert_eq!(store.pending_len().unwrap(), 1);
        // Remove the present one, then again: still no-op.
        store.remove_seq(seq(1, 0, 1)).unwrap();
        store.remove_seq(seq(1, 0, 1)).unwrap();
        assert_eq!(store.pending_len().unwrap(), 0);
    }

    // -- GH #228: dedicated commit thread ---------------------------------

    fn make_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap()
    }

    /// N concurrent `submit_batch` calls stalled behind a held
    /// `mutations` mutex all queue on the commit thread; on release the
    /// thread DRAINS them into very few cycles — the cross-flush group
    /// commit (N submissions sharing 1–2 fjall commits, not N).
    #[test]
    fn commit_thread_batches_concurrent_submits_into_few_commits() {
        const N: u32 = 32;
        let dir = tempfile::tempdir().unwrap();
        let store =
            std::sync::Arc::new(FjallIntentStore::open(&dir.path().join("intents")).unwrap());
        let rt = make_runtime();

        let baseline = store.commit_count();
        // Stall the commit thread (and the inline fast path's try_lock)
        // so every submission takes the queue path.
        let stall = store.core.mutations.lock().unwrap();
        let mut handles = Vec::new();
        for i in 0..N {
            let s = std::sync::Arc::clone(&store);
            handles.push(
                rt.spawn(async move { s.submit_batch(vec![intent(seq(1, i, 1), None)]).await }),
            );
        }
        // Let every submission enqueue while the thread is stalled.
        std::thread::sleep(std::time::Duration::from_millis(200));
        drop(stall);

        for h in handles {
            let out = rt.block_on(h).unwrap().expect("every submitter sees Ok");
            assert_eq!(out, vec![PutOutcome::Recorded]);
        }
        let commits = store.commit_count() - baseline;
        assert!(
            (1..=4).contains(&commits),
            "{N} concurrent submissions must group-commit into a few cycles, got {commits}",
        );
        assert_eq!(store.pending_len().unwrap(), N as usize);
    }

    /// More submissions than the queue bound: senders past the bound
    /// AWAIT queue space (backpressure is "wait", never an error), and
    /// every submission completes once the thread drains.
    #[test]
    fn commit_thread_backpressure_awaits_queue_space() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            std::sync::Arc::new(FjallIntentStore::open(&dir.path().join("intents")).unwrap());
        let rt = make_runtime();
        let n = u32::try_from(COMMIT_QUEUE_DEPTH).unwrap() + 16;

        let stall = store.core.mutations.lock().unwrap();
        let mut handles = Vec::new();
        for i in 0..n {
            let s = std::sync::Arc::clone(&store);
            handles.push(
                rt.spawn(async move { s.submit_batch(vec![intent(seq(2, i, 1), None)]).await }),
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        drop(stall);
        for h in handles {
            assert!(
                rt.block_on(h).unwrap().is_ok(),
                "an over-bound submission must wait for space, never error",
            );
        }
        assert_eq!(store.pending_len().unwrap(), n as usize);
    }

    /// Drop with jobs in the queue: `Drop` closes the channel and JOINS
    /// the thread, which drains + commits everything first — no lost
    /// acks, and the intents are durable across reopen.
    #[test]
    fn commit_thread_drains_queue_on_drop_without_losing_acks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intents");
        let mut rxs = Vec::new();
        {
            let store = FjallIntentStore::open(&path).unwrap();
            // Stall the thread so the jobs pile up in the queue.
            let stall = store.core.mutations.lock().unwrap();
            for i in 0..5u32 {
                let (done_tx, done_rx) = oneshot::channel();
                store
                    .commit_tx
                    .as_ref()
                    .unwrap()
                    .try_send(CommitJob {
                        records: encode_records(vec![intent(seq(3, i, 1), None)]),
                        done: done_tx,
                    })
                    .expect("queue has space");
                rxs.push(done_rx);
            }
            drop(stall);
            // `store` drops HERE — possibly with jobs still queued.
        }
        for rx in rxs {
            let out = rx.blocking_recv().expect("ack must not be lost on drop");
            assert_eq!(out.unwrap(), vec![PutOutcome::Recorded]);
        }
        let store = FjallIntentStore::open(&path).unwrap();
        assert_eq!(store.pending_len().unwrap(), 5, "drained jobs are durable");
    }

    /// Two same-idempotency-key submissions that may share ONE commit
    /// cycle dedup against each other (the in-cycle `claimed` map):
    /// first Recorded, second Duplicate(first's seq) — O3 holds across
    /// the group commit, in arrival order.
    #[test]
    fn commit_thread_dedups_same_key_across_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallIntentStore::open(&dir.path().join("intents")).unwrap();
        let key = [0x77u8; 16];
        let stall = store.core.mutations.lock().unwrap();
        let (tx1, rx1) = oneshot::channel();
        let (tx2, rx2) = oneshot::channel();
        let tx = store.commit_tx.as_ref().unwrap();
        tx.try_send(CommitJob {
            records: encode_records(vec![intent(seq(4, 0, 1), Some(key))]),
            done: tx1,
        })
        .unwrap();
        tx.try_send(CommitJob {
            records: encode_records(vec![intent(seq(4, 1, 1), Some(key))]),
            done: tx2,
        })
        .unwrap();
        drop(stall);
        assert_eq!(
            rx1.blocking_recv().unwrap().unwrap(),
            vec![PutOutcome::Recorded],
            "first arrival records",
        );
        assert_eq!(
            rx2.blocking_recv().unwrap().unwrap(),
            vec![PutOutcome::Duplicate(seq(4, 0, 1))],
            "second arrival dedups to the first, whether same-cycle or not",
        );
        assert_eq!(store.pending_len().unwrap(), 1);
    }

    /// A batch that is sent again can wait in the queue beside its first copy.
    /// It is one intent, and once it is gone nothing keeps its epoch.
    #[test]
    fn an_intent_sent_twice_in_one_cycle_is_counted_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallIntentStore::open(&dir.path().join("intents")).unwrap();
        let batch = || encode_records(vec![intent(seq(4, 0, 1), None)]);
        let kept = {
            let _guard = store.core.mutations.lock().unwrap();
            let cycle = vec![batch(), batch()];
            store.core.commit_groups_locked(cycle).unwrap()
        };
        assert_eq!(kept, vec![vec![PutOutcome::Recorded]; 2]);
        store.remove_seqs(&[seq(4, 0, 1)]).unwrap();
        let live: u64 = store.core.epochs.lock().unwrap().live.values().sum();
        assert_eq!(live, 0);
    }

    /// Two writes under one seq: only the one that the store holds may be
    /// acknowledged, for the log takes one of them.
    #[test]
    fn another_write_under_a_known_seq_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let durable = FjallIntentStore::open(&dir.path().join("intents")).unwrap();
        let memory = InMemIntentStore::new();
        let first = intent(seq(4, 0, 1), None);
        let mut other = first.clone();
        other.append.delta.hashed_key = [0xEE; 32];
        for store in [&durable as &dyn IntentStore, &memory] {
            assert!(store.put(first.clone()).unwrap().is_held());
            assert!(store.put(first.clone()).unwrap().is_held(), "sent again");
            assert!(!store.put(other.clone()).unwrap().is_held());
            let both = vec![other.clone(), first.clone()];
            let kept = store.put_batch(both).unwrap();
            assert_eq!(
                kept.iter().map(|o| o.is_held()).collect::<Vec<_>>(),
                [false, true]
            );
            assert_eq!(store.pending_len().unwrap(), 1);
        }
    }

    /// Sequential submissions from one task take the inline fast path
    /// (uncontended store, empty queue): one commit each — no channel
    /// hop — and per-submitter ordering is preserved.
    #[test]
    fn submit_batch_fast_path_commits_inline_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallIntentStore::open(&dir.path().join("intents")).unwrap();
        let rt = make_runtime();
        let baseline = store.commit_count();
        rt.block_on(async {
            let a = store
                .submit_batch(vec![intent(seq(5, 0, 1), None), intent(seq(5, 1, 1), None)])
                .await
                .unwrap();
            assert_eq!(a, vec![PutOutcome::Recorded, PutOutcome::Recorded]);
            let b = store
                .submit_batch(vec![intent(seq(5, 2, 1), None)])
                .await
                .unwrap();
            assert_eq!(b, vec![PutOutcome::Recorded]);
        });
        assert_eq!(
            store.commit_count() - baseline,
            2,
            "uncontended fast path = one inline commit per submission",
        );
        let ordered: Vec<_> = store
            .pending()
            .unwrap()
            .iter()
            .map(|i| i.perspective_seq)
            .collect();
        assert_eq!(ordered, vec![seq(5, 0, 1), seq(5, 1, 1), seq(5, 2, 1)]);
    }

    /// The default-trait `submit_batch` (`InMemIntentStore`) runs `put_batch` inline
    /// with identical outcomes — sync impls stay hop-free.
    #[test]
    fn submit_batch_default_impl_matches_put_batch() {
        let store: std::sync::Arc<dyn IntentStore> = std::sync::Arc::new(InMemIntentStore::new());
        let rt = make_runtime();
        let key = [0x21u8; 16];
        let out = rt
            .block_on(store.submit_batch(vec![
                intent(seq(6, 0, 1), Some(key)),
                intent(seq(6, 1, 1), Some(key)),
            ]))
            .unwrap();
        // NB: the InMem put_batch dedup checks the committed map only, so
        // the in-batch duplicate behaviour matches put_batch (both record
        // through `put`-equivalent semantics: second same-key entry dedups).
        assert_eq!(out[0], PutOutcome::Recorded);
        assert_eq!(store.pending_len().unwrap(), 1);
        assert_eq!(out[1], PutOutcome::Duplicate(seq(6, 0, 1)));
    }
}
