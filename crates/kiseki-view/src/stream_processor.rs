//! Stream processor — consumes deltas from the Log and advances View watermarks.
//!
//! Implements the Log → View data path. For each tracked view, reads deltas
//! from its source shards starting at the view's current watermark,
//! then advances the watermark to the highest consumed sequence.
//!
//! The `DeltaHandler` trait allows callers to process deltas as they arrive
//! (e.g., decrypt payloads for view materialization, update directory indexes).
//! The default `NoopHandler` just advances watermarks without processing.
//!
//! The stream processor is pull-based: call `poll()` to process one
//! batch of deltas per view. Production would run this in a background
//! task on a timer or triggered by `DeltaCommitted` events.

use kiseki_common::ids::{SequenceNumber, ShardId, ViewId};
use kiseki_log::delta::Delta;
use kiseki_log::traits::{LogOps, ReadDeltasRequest};

use crate::view::{ViewOps, ViewState, ViewStore};

/// Callback for processing deltas during stream consumption.
///
/// Implement this trait to materialize view content from deltas.
/// The handler is called for each batch of deltas consumed from a shard.
pub trait DeltaHandler {
    /// Process a batch of deltas consumed from the log.
    ///
    /// Called after deltas are read but before the watermark is advanced.
    /// Implementations may decrypt payloads, update directory indexes,
    /// or build materialized view content.
    fn handle_deltas(&mut self, deltas: &[Delta]);
}

/// No-op handler — advances watermarks without processing delta content.
pub struct NoopHandler;

impl DeltaHandler for NoopHandler {
    fn handle_deltas(&mut self, _deltas: &[Delta]) {}
}

/// Decrypting handler — decrypts delta payloads via a caller-provided
/// function. The decrypt function receives ciphertext and returns
/// plaintext (or the original bytes on failure).
///
/// Used by the server runtime to materialize decrypted view content
/// without pulling `kiseki-crypto` into the view crate.
pub struct DecryptingHandler<F: FnMut(&[u8]) -> Vec<u8>> {
    decrypt: F,
    /// Accumulated decrypted payloads from the last `handle_deltas` call.
    pub decrypted: Vec<Vec<u8>>,
}

impl<F: FnMut(&[u8]) -> Vec<u8>> DecryptingHandler<F> {
    /// Create a decrypting handler with the given decrypt function.
    pub fn new(decrypt: F) -> Self {
        Self {
            decrypt,
            decrypted: Vec::new(),
        }
    }
}

impl<F: FnMut(&[u8]) -> Vec<u8>> DeltaHandler for DecryptingHandler<F> {
    fn handle_deltas(&mut self, deltas: &[Delta]) {
        self.decrypted.clear();
        for delta in deltas {
            if delta.payload.ciphertext.is_empty() {
                continue;
            }
            let plaintext = (self.decrypt)(&delta.payload.ciphertext);
            self.decrypted.push(plaintext);
        }
    }
}

/// The views a stream processor advances. It asks for one thing at a time,
/// so that nothing of the store is held while it waits for the log.
pub trait TrackedViews {
    /// Where the view is, and the shards it reads. `None` if it is gone.
    fn position(&self, view_id: ViewId) -> Option<(SequenceNumber, Vec<ShardId>)>;

    /// See [`ViewOps::advance_watermark`]. Where the view is afterwards.
    fn advance(
        &mut self,
        view_id: ViewId,
        to: SequenceNumber,
        caught_up_at_ms: Option<u64>,
    ) -> Option<SequenceNumber>;
}

impl<V: ViewOps> TrackedViews for V {
    fn position(&self, view_id: ViewId) -> Option<(SequenceNumber, Vec<ShardId>)> {
        let view = self.get_view(view_id).ok()?;
        (view.state != ViewState::Discarded)
            .then(|| (view.watermark, view.descriptor.source_shards.clone()))
    }

    fn advance(
        &mut self,
        view_id: ViewId,
        to: SequenceNumber,
        caught_up_at_ms: Option<u64>,
    ) -> Option<SequenceNumber> {
        let _ = self.advance_watermark(view_id, to, caught_up_at_ms);
        Some(self.get_view(view_id).ok()?.watermark)
    }
}

/// The store that the gateway reads too. A read takes this lock on a worker of
/// the runtime. Held while the processor waited for the log, it could stop
/// that worker with the task that the log was waiting for
/// (`specs/escalations/2026-12-23-a-shard-stopped-answering-reads.md`).
impl TrackedViews for std::sync::Arc<parking_lot::RwLock<ViewStore>> {
    fn position(&self, view_id: ViewId) -> Option<(SequenceNumber, Vec<ShardId>)> {
        self.read().position(view_id)
    }

    fn advance(
        &mut self,
        view_id: ViewId,
        to: SequenceNumber,
        caught_up_at_ms: Option<u64>,
    ) -> Option<SequenceNumber> {
        self.write().advance(view_id, to, caught_up_at_ms)
    }
}

/// Stream processor with explicit view ID tracking.
///
/// Bridges Log → View by polling deltas from source shards
/// and advancing view watermarks. Optionally processes delta
/// content via a `DeltaHandler`.
pub struct TrackedStreamProcessor<
    'a,
    L: LogOps + ?Sized,
    V: TrackedViews,
    H: DeltaHandler = NoopHandler,
> {
    log: &'a L,
    views: &'a mut V,
    tracked_views: Vec<kiseki_common::ids::ViewId>,
    handler: H,
}

impl<'a, L: LogOps + ?Sized, V: TrackedViews> TrackedStreamProcessor<'a, L, V, NoopHandler> {
    /// Create a new tracked stream processor (no delta processing).
    pub fn new(log: &'a L, views: &'a mut V) -> Self {
        Self {
            log,
            views,
            tracked_views: Vec::new(),
            handler: NoopHandler,
        }
    }
}

impl<'a, L: LogOps + ?Sized, V: TrackedViews, H: DeltaHandler> TrackedStreamProcessor<'a, L, V, H> {
    /// Create a stream processor with a custom delta handler.
    pub fn with_handler(log: &'a L, views: &'a mut V, handler: H) -> Self {
        Self {
            log,
            views,
            tracked_views: Vec::new(),
            handler,
        }
    }

    /// Register a view for delta consumption.
    pub fn track(&mut self, view_id: kiseki_common::ids::ViewId) {
        if !self.tracked_views.contains(&view_id) {
            self.tracked_views.push(view_id);
        }
    }

    /// Poll all tracked views, consuming available deltas from the log.
    ///
    /// For each view, reads deltas from all source shards starting at
    /// the current watermark, passes them to the `DeltaHandler`, then
    /// advances the watermark. Multi-shard views consume from each
    /// shard independently and advance to the minimum consumed position
    /// across all shards (consistent prefix, I-V2).
    ///
    /// Returns the total number of deltas consumed across all views.
    pub async fn poll(&mut self, now_ms: u64) -> u64 {
        let mut total = 0;

        for i in 0..self.tracked_views.len() {
            let view_id = self.tracked_views[i];
            let Some((watermark, source_shards)) = self.views.position(view_id) else {
                continue;
            };
            let report_shards = source_shards.clone();
            let mut consumed = watermark;

            // Track the minimum max_seq across shards for consistent prefix.
            // Each shard's position folds in with `min`. Before, both match
            // arms kept the running value, so the view advanced to the
            // first shard's position even when a later shard was behind,
            // and a shard whose read failed was skipped rather than
            // holding the view back (I-V2).
            let mut min_max_seq: Option<SequenceNumber> = None;
            let mut fold = |seq: SequenceNumber| {
                min_max_seq = Some(min_max_seq.map_or(seq, |m| m.min(seq)));
            };
            // Whether every source shard was read to its tip, and the
            // highest position any of them reached. The view is caught up
            // only if both hold and the minimum equals that highest.
            let mut all_at_tip = true;
            let mut highest = watermark;

            for shard_id in source_shards {
                let from = SequenceNumber(watermark.0 + 1);
                let to = SequenceNumber(from.0.saturating_add(999));

                let Ok(deltas) = self
                    .log
                    .read_deltas(ReadDeltasRequest { shard_id, from, to })
                    .await
                else {
                    // An unreadable shard holds the view where it is.
                    fold(watermark);
                    all_at_tip = false;
                    continue;
                };

                if deltas.is_empty() {
                    // No new deltas on this shard — don't advance past watermark.
                    fold(watermark);
                    continue;
                }

                // Pass deltas to handler for processing.
                self.handler.handle_deltas(&deltas);

                let max_seq = deltas
                    .iter()
                    .map(|d| d.header.sequence)
                    .max()
                    .unwrap_or(watermark);

                total += deltas.len() as u64;
                // A full window may stop short of the tip.
                if max_seq >= to {
                    all_at_tip = false;
                }
                highest = highest.max(max_seq);

                // For multi-shard: advance to the minimum across shards.
                fold(max_seq);
            }

            if let Some(advance_to) = min_max_seq {
                let caught_up = all_at_tip && advance_to >= highest;
                consumed = self
                    .views
                    .advance(view_id, advance_to, caught_up.then_some(now_ms))
                    .unwrap_or(watermark);
            }
            // I-V1: the view is a log consumer at its watermark on every
            // source shard, so the GC boundary never passes it.
            let name = kiseki_log::traits::view_consumer(view_id);
            for shard_id in &report_shards {
                // Review F1: deltas below the boundary are gone (prune is
                // `seq < b`), so a view with `w + 1 < b` cannot be derived
                // from the log. Reported, it would hold the boundary below
                // the current one and stop GC for good; it is logged and
                // left out instead. Rebuilding it from the shard base is
                // owed.
                let boundary = self
                    .log
                    .gc_boundary(*shard_id)
                    .await
                    .unwrap_or(SequenceNumber(0));
                if consumed.0.saturating_add(1) < boundary.0 {
                    tracing::warn!(
                        view = %view_id.0,
                        shard = %shard_id.0,
                        watermark = consumed.0,
                        gc_boundary = boundary.0,
                        "view is below its shard's GC boundary: not derivable from the log, not reported as a consumer",
                    );
                    continue;
                }
                self.log
                    .report_consumer_position(*shard_id, &name, consumed);
            }
        }

        total
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptor::{ConsistencyModel, ProtocolSemantics, ViewDescriptor};
    use crate::view::ViewStore;
    use kiseki_common::ids::{NodeId, OrgId, ShardId, ViewId};
    use kiseki_log::shard::ShardConfig;
    use kiseki_log::store::MemShardStore;
    use kiseki_log::traits::AppendDeltaRequest;
    use parking_lot::RwLock;
    use std::sync::Arc;

    fn append(log: &MemShardStore, shard: ShardId, tenant: OrgId, key: u8) {
        let req = AppendDeltaRequest {
            shard_id: shard,
            tenant_id: tenant,
            operation: kiseki_log::OperationType::Create,
            timestamp: kiseki_common::time::DeltaTimestamp {
                hlc: kiseki_common::time::HybridLogicalClock {
                    physical_ms: 1000,
                    logical: 0,
                    node_id: NodeId(1),
                },
                wall: kiseki_common::time::WallTime {
                    millis_since_epoch: 1000,
                    timezone: "UTC".into(),
                },
                quality: kiseki_common::time::ClockQuality::Ntp,
            },
            hashed_key: [key; 32],
            chunk_refs: vec![],
            payload: vec![0xab; 16],
            has_inline_data: false,
        };
        futures_lite_block_on(log.append_delta(req)).unwrap();
    }

    fn futures_lite_block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }

    fn one_shard_view(log: &MemShardStore, n: u8) -> (ViewStore, ViewId) {
        let tenant = OrgId(uuid::Uuid::from_u128(100));
        let a = ShardId(uuid::Uuid::from_u128(1));
        log.create_shard(a, tenant, NodeId(1), ShardConfig::default());
        for k in 0..n {
            append(log, a, tenant, k);
        }
        let view_id = ViewId(uuid::Uuid::from_u128(301));
        let mut views = ViewStore::new();
        views
            .create_view(ViewDescriptor {
                view_id,
                tenant_id: tenant,
                source_shards: vec![a],
                protocol: ProtocolSemantics::Posix,
                consistency: ConsistencyModel::ReadYourWrites,
                discardable: true,
                version: 1,
            })
            .unwrap();
        (views, view_id)
    }

    /// The gateway reads the store the processor advances. Nothing of it is
    /// held between two steps of the processor, which wait for the log.
    #[test]
    fn a_reader_does_not_wait_for_the_log() {
        struct Reader(Arc<RwLock<ViewStore>>);
        impl DeltaHandler for Reader {
            fn handle_deltas(&mut self, _deltas: &[Delta]) {
                // Here, or the processor blocks on its own lock next.
                assert!(self.0.try_write().is_some(), "the store is locked");
            }
        }
        let log = MemShardStore::new();
        let (views, view_id) = one_shard_view(&log, 3);
        let mut views = Arc::new(RwLock::new(views));
        let reader = Reader(Arc::clone(&views));
        let mut sp = TrackedStreamProcessor::with_handler(&log, &mut views, reader);
        sp.track(view_id);
        assert_eq!(futures_lite_block_on(sp.poll(1)), 3);
        let after = views.read().position(view_id).unwrap().0;
        assert_eq!(after, SequenceNumber(3));
    }

    /// I-V1: a view is a log consumer, so the GC boundary never passes
    /// its watermark. The hydrator has consumed all six deltas; the view
    /// polled after three. A GC must keep deltas 4..=6 for the view.
    #[test]
    fn a_lagging_view_holds_the_gc_boundary() {
        let log = MemShardStore::new();
        let (mut views, view_id) = one_shard_view(&log, 3);
        let tenant = OrgId(uuid::Uuid::from_u128(100));
        let a = ShardId(uuid::Uuid::from_u128(1));
        log.register_consumer(a, "hydrator", SequenceNumber(0))
            .unwrap();
        {
            let mut sp = TrackedStreamProcessor::new(&log, &mut views);
            sp.track(view_id);
            futures_lite_block_on(sp.poll(1));
        }
        assert_eq!(
            views.get_view(view_id).unwrap().watermark,
            SequenceNumber(3)
        );
        for k in 3..6 {
            append(&log, a, tenant, k);
        }
        log.advance_watermark(a, "hydrator", SequenceNumber(6))
            .unwrap();
        futures_lite_block_on(log.truncate_log(a)).unwrap();
        let rest = futures_lite_block_on(log.read_deltas(kiseki_log::traits::ReadDeltasRequest {
            shard_id: a,
            from: SequenceNumber(4),
            to: SequenceNumber(6),
        }))
        .unwrap();
        assert_eq!(rest.len(), 3, "GC pruned deltas the view has not consumed");
    }

    /// I-V1 review F1: a view already below its shard's GC boundary (made
    /// after the log was pruned past a full read window) cannot be derived
    /// from the log. Reported, it would pin the boundary for good; it is
    /// not reported, so GC goes on.
    #[test]
    fn a_view_below_the_gc_boundary_does_not_pin_gc() {
        let log = MemShardStore::new();
        let (mut views, view_id) = one_shard_view(&log, 0);
        let tenant = OrgId(uuid::Uuid::from_u128(100));
        let a = ShardId(uuid::Uuid::from_u128(1));
        log.register_consumer(a, "hydrator", SequenceNumber(0))
            .unwrap();
        for k in 0..1200u32 {
            append(&log, a, tenant, u8::try_from(k % 251).unwrap());
        }
        log.advance_watermark(a, "hydrator", SequenceNumber(1200))
            .unwrap();
        futures_lite_block_on(log.truncate_log(a)).unwrap();
        {
            let mut sp = TrackedStreamProcessor::new(&log, &mut views);
            sp.track(view_id);
            futures_lite_block_on(sp.poll(1));
        }
        for k in 0..10u8 {
            append(&log, a, tenant, k);
        }
        log.advance_watermark(a, "hydrator", SequenceNumber(1210))
            .unwrap();
        futures_lite_block_on(log.truncate_log(a)).unwrap();
        assert_eq!(
            futures_lite_block_on(log.gc_boundary(a)).unwrap(),
            SequenceNumber(1210),
            "a view stranded below the boundary pinned GC"
        );
    }

    /// I-CS2 (`bridge_I_CS2`'s `hserve`): the freshness stamp is a time at
    /// which the view had consumed its shard to the tip. With 1,200 deltas
    /// the first poll reads a full window of 1,000 and is still behind, so
    /// the stamp must not move; the second poll reaches the tip and
    /// stamps. Before, the first poll stamped too.
    #[test]
    fn a_view_behind_its_shard_is_not_stamped_fresh() {
        let log = MemShardStore::new();
        let (mut views, view_id) = one_shard_view(&log, 0);
        let tenant = OrgId(uuid::Uuid::from_u128(100));
        let a = ShardId(uuid::Uuid::from_u128(1));
        for k in 0..1200u32 {
            append(&log, a, tenant, u8::try_from(k % 251).unwrap());
        }
        let mut sp = TrackedStreamProcessor::new(&log, &mut views);
        sp.track(view_id);
        futures_lite_block_on(sp.poll(5_000));
        let v = views.get_view(view_id).unwrap();
        assert_eq!(v.watermark, SequenceNumber(1000), "first window");
        assert_eq!(
            v.last_advanced_ms, 0,
            "stamped fresh while 200 deltas behind"
        );

        let mut sp = TrackedStreamProcessor::new(&log, &mut views);
        sp.track(view_id);
        futures_lite_block_on(sp.poll(9_000));
        let v = views.get_view(view_id).unwrap();
        assert_eq!(v.watermark, SequenceNumber(1200));
        assert_eq!(v.last_advanced_ms, 9_000, "caught up, so stamped");
    }

    /// I-V2: a view over two shards advances only as far as the shard
    /// that is behind. Shard A holds 3 deltas and shard B 1, so the view
    /// stops at 1. Before, it took the first shard's position, 3.
    #[test]
    fn a_multi_shard_view_advances_to_the_slowest_shard() {
        let tenant = OrgId(uuid::Uuid::from_u128(100));
        let a = ShardId(uuid::Uuid::from_u128(1));
        let b = ShardId(uuid::Uuid::from_u128(2));
        let log = MemShardStore::new();
        for shard in [a, b] {
            log.create_shard(shard, tenant, NodeId(1), ShardConfig::default());
        }
        for k in 0..3 {
            append(&log, a, tenant, k);
        }
        append(&log, b, tenant, 9);

        let view_id = ViewId(uuid::Uuid::from_u128(300));
        let mut views = ViewStore::new();
        views
            .create_view(ViewDescriptor {
                view_id,
                tenant_id: tenant,
                source_shards: vec![a, b],
                protocol: ProtocolSemantics::Posix,
                consistency: ConsistencyModel::ReadYourWrites,
                discardable: true,
                version: 1,
            })
            .unwrap();
        let mut sp = TrackedStreamProcessor::new(&log, &mut views);
        sp.track(view_id);
        futures_lite_block_on(sp.poll(1000));
        assert_eq!(
            views.get_view(view_id).unwrap().watermark,
            SequenceNumber(1)
        );
    }
}
