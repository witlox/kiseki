//! ADR-047 `LeaderSink` — the leader-only incorporator: the seam to the Raft
//! log and the drain-all incorporation algorithm.
//!
//! Phases 1–2 ([`crate::intent`]) own the perspective sequence, the durable
//! intent record, and the per-replica [`IntentStore`]. This module is the
//! **consensus logic** that drains those intents into the Raft log *after*
//! the client has already been acked (the ADR-047 decoupling).
//!
//! **`LeaderSink` (the redesign).** The stability watermark is gone. The shard
//! LEADER is the sole incorporator: the durability fan *tries the leader first*
//! (an acked intent it missed is pulled from the voters), and its committer
//! simply drains its OWN store ascending-by-perspective-seq into the Raft log
//! in BATCHES of up to [`DRAIN_BATCH_CAP`] — no peer gossip, no majority
//! watermark. There is exactly one writer (the Raft leader) appending; the
//! state machine's per-intent gate (the settled floor and the set of sequences
//! above it, ADR-047 R3-1) makes re-incorporation safe.
//!
//! 1. [`IncorporationSink`] — the abstract seam to the real Raft log. PART 8
//!    deletes the global-floor read; the sink only appends batches. The SM
//!    apply gate is authoritative.
//! 2. [`Committer::run`] — drains ALL local pending intents (no floor filter;
//!    the broken global floor silently dropped legitimate writes per PART 6),
//!    batches them at [`DRAIN_BATCH_CAP`] per pass, appends each batch via the
//!    sink, then prunes the *successfully appended* seqs only.
//! 3. [`restore_into`]: what a round's answers hold goes into the leader's
//!    store. Which answers suffice is [`crate::round`]'s to say.

use std::collections::BTreeSet;

use crate::intent::{IntentError, IntentStore, PerspectiveSeq, WriteIntent};

/// Per-pass cap on the number of intents one [`Committer::run`] hands to the
/// sink in a single batch (PART 8 §U / Finding U). The drain loop may run
/// multiple back-to-back passes if the pending queue is deeper than this, but
/// no single Raft round absorbs more than [`DRAIN_BATCH_CAP`] entries — so a
/// recovery-time queue of millions of intents can't lock up the committer
/// thread or the SM apply pipeline for an unbounded duration.
pub const DRAIN_BATCH_CAP: usize = 1_000;

/// The seam between the async committer and the Raft log (ADR-047 §3).
///
/// The committer is pure algorithm; this trait is where its output lands in
/// the real, replicated log. The Raft-backed implementation arrives in phase 5
/// — until then [`RecordingSink`] stands in for tests.
///
/// **The state-machine apply gate is the source of truth.** PART 8 deletes
/// the global-floor read; the SM's settled floor and set authoritatively
/// dedup. The sink only appends batches; per-intent dedup happens replicated
/// and identically on every replica.
pub trait IncorporationSink {
    /// Append `ordered` (already ascending by perspective-seq) to the Raft
    /// log as one batched [`crate::raft_store::LogCommand::IncorporateIntents`]
    /// command. The SM apply runs the per-intent gate, so a re-fanned /
    /// replayed / re-gathered seq is a no-op there.
    ///
    /// # Errors
    /// Backing-store / Raft-append failure.
    fn incorporate(&mut self, ordered: &[WriteIntent]) -> Result<(), IntentError>;
}

/// In-memory [`IncorporationSink`] for tests: records every incorporated
/// intent in the order it was appended. PART 8 removes the floor cache — the
/// SM apply gate is authoritative.
#[derive(Default)]
pub struct RecordingSink {
    /// Every incorporated seq, in incorporation order (one entry per intent).
    pub incorporated: Vec<PerspectiveSeq>,
    /// Every incorporated intent, in incorporation order.
    pub intents: Vec<WriteIntent>,
    /// Batch boundaries — the index in [`Self::incorporated`] where each batch
    /// begins. Useful for assertions like "the drain split into 3 batches".
    pub batch_starts: Vec<usize>,
}

impl RecordingSink {
    /// Empty sink — nothing incorporated yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl IncorporationSink for RecordingSink {
    fn incorporate(&mut self, ordered: &[WriteIntent]) -> Result<(), IntentError> {
        self.batch_starts.push(self.incorporated.len());
        for intent in ordered {
            self.incorporated.push(intent.perspective_seq);
            self.intents.push(intent.clone());
        }
        Ok(())
    }
}

/// The async committer (ADR-047 `LeaderSink`): drains the LEADER's own
/// [`IntentStore`] into the Raft log behind an [`IncorporationSink`],
/// idempotently. No watermark, no peer reports — the single-incorporator model.
///
/// PART 8 changes the contract:
/// - **No floor filter.** PART 6 proved the global floor silently dropped
///   legitimate multi-writer late arrivals (newer-seq applied first → older-
///   seq filtered out). The SM apply gate is authoritative — drain ALL
///   pending and let the SM dedup.
/// - **Per-pass batch cap.** [`DRAIN_BATCH_CAP`] = 1 000 items per `incorporate`
///   call so one Raft round absorbs at most that many; recovery floods can't
///   monopolize the committer thread (Finding U).
/// - **Per-intent prune.** Prune is removed from this loop; the supervisor's
///   off-band prune (driven by what the SM has settled) handles it.
///
/// TODO(ADR-047 MF-4): the client `idempotency_key` dedup index is not yet
/// built. For now the gate collapses re-gathers, re-fans, and replays of the
/// SAME seq, but a re-ingressed client retry
/// minting a FRESH seq + same `idempotency_key` would incorporate twice.
pub struct Committer;

impl Committer {
    /// Run one drain-all committer pass (`LeaderSink` steady state, PART 8).
    ///
    /// The caller MUST be the shard leader (the leader-only supervisor enforces
    /// this — see `RaftShardStore`). An acked intent the leader
    /// missed is restored into `store` first (recovery, or the periodic pull),
    /// so this incorporates purely from `store`:
    ///
    /// 1. Read ALL pending intents from the store — **no floor filter** (PART 6
    ///    bug: a global floor silently drops legitimate older-seq writes from
    ///    other writers; the SM's per-intent dedup is authoritative).
    /// 2. Sort ascending by perspective-seq (LWW order for same-name writes).
    /// 3. Walk in batches of up to [`DRAIN_BATCH_CAP`] entries; for each batch
    ///    call [`IncorporationSink::incorporate`] (one batched Raft round per
    ///    batch). Stop on the first error.
    ///
    /// **Pruning is OFF-BAND.** This loop does NOT call [`IntentStore::prune`]
    /// any more (Finding T): the supervisor reads the SM's recent-incorporated
    /// snapshot every tick and per-intent-prunes the local store. That keeps
    /// the consensus apply path isolated from intent-store I/O faults.
    ///
    /// # Returns
    /// The number of intents incorporated (`0` if the store was empty).
    ///
    /// # Errors
    /// Propagates [`IntentError`] from [`IntentStore::pending`] or
    /// [`IncorporationSink::incorporate`].
    pub fn run(
        store: &dyn IntentStore,
        sink: &mut dyn IncorporationSink,
    ) -> Result<usize, IntentError> {
        // ADR-047 hot-path timer (committer.read_pending) — wraps
        // the store.pending() read. On fjall this is one snapshot
        // scan of the WAL; on a cold store it's a no-op early-out.
        let pending_res = kiseki_tracing::hot_span!("committer.read_pending", { store.pending() });
        let mut pending = pending_res?;
        if pending.is_empty() {
            return Ok(0);
        }
        // Perspective-seq ascending: same-name LWW order on append.
        // ADR-047 hot-path timer (committer.sort_and_filter) —
        // ascending sort; despite the brief's "filter" naming the
        // PART-8 reframe deleted the floor filter, so this is pure
        // sort cost (O(n log n) on the batch size).
        kiseki_tracing::hot_span!("committer.sort_and_filter", {
            pending.sort_by_key(|intent| intent.perspective_seq);
        });

        // Walk in DRAIN_BATCH_CAP batches; each batch is one Raft round.
        let mut total = 0usize;
        for batch in pending.chunks(DRAIN_BATCH_CAP) {
            // ADR-047 hot-path timer (committer.sink_incorporate)
            // — THE Raft round cost. Per-batch (not per-intent):
            // a 1000-entry batch is one observation.
            let inc_res = kiseki_tracing::hot_span!("committer.sink_incorporate", {
                sink.incorporate(batch)
            });
            inc_res?;
            total += batch.len();
        }
        // ADR-047 hot-path timer (committer.prune) — PART-8 §T
        // moved prune off-band to the supervisor; this site fires
        // only when an in-loop prune call comes back. Kept for
        // symmetry with the brief's per-step list so a future revert
        // would be observable.
        kiseki_tracing::hot_span!("committer.prune", {
            // No-op: prune is off-band per PART 8 §T.
        });
        Ok(total)
    }
}

// ---------------------------------------------------------------------------
// Election intent-recovery (ADR-047 phase 4 / gate-1 O2)
// ---------------------------------------------------------------------------

/// Load recovered intents into the new leader's local store so the committer
/// can incorporate them. Idempotent: re-running with the same set is a no-op
/// (the store keys by perspective-seq). Returns the number newly inserted.
///
/// It does **not** filter against the log. The caller drops what the state
/// machine has settled, and the state machine itself catches the rest.
///
/// A seq the store already holds is skipped, not re-put: the periodic pull
/// gathers the whole backlog each time, and a put takes the lock the ack path
/// uses.
///
/// # Errors
/// Propagates [`IntentError`] from [`IntentStore::pending`] or
/// [`IntentStore::put`].
pub fn restore_into(
    target: &dyn IntentStore,
    recovered: &[WriteIntent],
) -> Result<usize, IntentError> {
    let existing: BTreeSet<PerspectiveSeq> = target.pending_seqs()?.into_iter().collect();
    let mut inserted = 0;
    for intent in recovered {
        if existing.contains(&intent.perspective_seq) {
            continue;
        }
        // Without its key: the store may hold another write under that, and
        // would drop this one, which may be acknowledged.
        target.put(WriteIntent {
            idempotency_key: None,
            ..intent.clone()
        })?;
        inserted += 1;
    }
    Ok(inserted)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::delta::OperationType;
    use crate::intent::{IdempotencyKey, InMemIntentStore, PutOutcome};
    use crate::traits::{AppendChunkAndDeltaRequest, AppendDeltaRequest};
    use kiseki_common::ids::{NodeId, OrgId, ShardId};
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};

    // Minimal copies of the phase-2 test helpers (kept private to `intent`'s
    // test module, so duplicated here per the phase-3 plan).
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

    // ---- Committer::run (`LeaderSink` drain-all) ----------------------------

    fn fill(store: &InMemIntentStore, seqs: &[PerspectiveSeq]) {
        for s in seqs {
            assert_eq!(store.put(intent(*s, None)).unwrap(), PutOutcome::Recorded);
        }
    }

    #[test]
    fn run_drains_all_pending_in_ascending_order() {
        let store = InMemIntentStore::new();
        // Insert out of order; the sink must see ascending seq.
        fill(&store, &[seq(3, 0, 1), seq(1, 0, 1), seq(2, 0, 1)]);
        let mut sink = RecordingSink::new();
        // `LeaderSink` PART 8: no watermark, no floor — drain the whole store.
        let n = Committer::run(&store, &mut sink).unwrap();
        assert_eq!(n, 3);
        assert_eq!(
            sink.incorporated,
            vec![seq(1, 0, 1), seq(2, 0, 1), seq(3, 0, 1)]
        );
    }

    #[test]
    fn run_drains_single_idle_intent() {
        // The B3 case: a single pending intent on an otherwise-idle shard MUST
        // drain (the old exclusive watermark never drained the latest/only one).
        let store = InMemIntentStore::new();
        fill(&store, &[seq(7, 0, 1)]);
        let mut sink = RecordingSink::new();
        let n = Committer::run(&store, &mut sink).unwrap();
        assert_eq!(n, 1);
        assert_eq!(sink.incorporated, vec![seq(7, 0, 1)]);
    }

    #[test]
    fn run_does_not_prune_store_pruning_is_off_band() {
        // PART 8 §T — `Committer::run` no longer prunes; the supervisor does
        // per-intent prune off-band. The store retains its entries until the
        // supervisor's prune runs.
        let store = InMemIntentStore::new();
        fill(&store, &[seq(1, 0, 1), seq(2, 0, 1), seq(3, 0, 1)]);
        let mut sink = RecordingSink::new();
        let n = Committer::run(&store, &mut sink).unwrap();
        assert_eq!(n, 3);
        // Store still holds all three — supervisor will per-intent prune them.
        assert_eq!(store.pending_len().unwrap(), 3);
    }

    #[test]
    fn run_empty_store_returns_zero() {
        let store = InMemIntentStore::new();
        let mut sink = RecordingSink::new();
        assert_eq!(Committer::run(&store, &mut sink).unwrap(), 0);
        assert_eq!(sink.incorporated, [] as [crate::intent::PerspectiveSeq; 0]);
    }

    /// PART 8 §U — drain-all caps each pass at `DRAIN_BATCH_CAP`. A store
    /// with 2500 entries splits into 3 batches (1000 + 1000 + 500).
    #[test]
    fn drain_all_batches_at_cap() {
        let store = InMemIntentStore::new();
        // Seed 2500 ascending seqs. Use distinct physical_ms so they sort
        // unambiguously.
        let seqs: Vec<PerspectiveSeq> = (1..=2500u64).map(|i| seq(i, 0, 1)).collect();
        fill(&store, &seqs);

        let mut sink = RecordingSink::new();
        let n = Committer::run(&store, &mut sink).unwrap();
        assert_eq!(n, 2500);
        assert_eq!(
            sink.batch_starts.len(),
            3,
            "drain must split into exactly 3 batches at cap 1000",
        );
        assert_eq!(sink.batch_starts, vec![0, 1000, 2000]);
        assert_eq!(sink.incorporated.len(), 2500);
    }

    #[test]
    fn restore_into_is_idempotent() {
        let recovered = vec![
            intent(seq(1, 0, 1), None),
            intent(seq(2, 0, 1), None),
            intent(seq(3, 0, 1), None),
        ];
        let target = InMemIntentStore::new();
        let first = restore_into(&target, &recovered).unwrap();
        assert_eq!(first, 3, "all three newly inserted on first restore");
        assert_eq!(target.pending_len().unwrap(), 3);

        let second = restore_into(&target, &recovered).unwrap();
        assert_eq!(second, 0, "re-restore inserts nothing new (idempotent)");
        assert_eq!(target.pending_len().unwrap(), 3);
        let pending: Vec<_> = target
            .pending()
            .unwrap()
            .iter()
            .map(|i| i.perspective_seq)
            .collect();
        assert_eq!(pending, vec![seq(1, 0, 1), seq(2, 0, 1), seq(3, 0, 1)]);
    }

    /// Another node acknowledged the second write under the key of the first.
    /// Both are restored.
    #[test]
    fn a_write_is_restored_beside_one_with_its_key() {
        let target = InMemIntentStore::new();
        let key = Some([7; 16]);
        target.put(intent(seq(1, 0, 1), key)).unwrap();
        restore_into(&target, &[intent(seq(2, 0, 2), key)]).unwrap();
        assert_eq!(target.pending_len().unwrap(), 2);
    }
}
