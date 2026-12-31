//! Per-shard slab-EC compactor task — ADR-048 §"Compactor task".
//!
//! Runs on the shard leader. Scans compositions in slab-eligible
//! pools for pending `Hot`-tagged chunks, packs them into slabs via
//! [`SlabBuilder`], encodes via [`encode_slab`], persists through
//! [`SlabStore`], and emits a `MigrateChunkLocations` Raft delta to
//! flip the per-chunk `ChunkRefLocation` from Hot to Cold. The hot copy
//! stays until the object is deleted, and reads go on using it: the
//! gateway does not understand what is packed here (ADR-048, "What
//! ships").
//!
//! Backpressure: every flushed slab calls `backlog.drain()`; each
//! candidate chunk arriving in the migration queue calls
//! `backlog.record(now)`. The gateway reads
//! `backlog.is_over_threshold()` to gate
//! `WriteSurface::is_async_ack_eligible`.

#![allow(
    clippy::doc_markdown,
    clippy::cast_possible_truncation,
    clippy::manual_let_else,
    clippy::unwrap_used,
    clippy::needless_pass_by_value,
    clippy::unnecessary_wraps,
    clippy::cast_precision_loss,
    clippy::unused_async
)]

use std::sync::Arc;
use std::time::Duration;

use kiseki_chunk::slab::{encode_slab, SlabBuilder};
use kiseki_chunk::AsyncChunkOps;
use kiseki_common::ids::{ChunkId, CompositionId, NamespaceId, ShardId};
use kiseki_common::{ChunkRefLocation, SlabId};
use kiseki_composition::composition::{Composition, CompositionStore};
use kiseki_composition::CompositionOps as _;
use kiseki_log::traits::LogOps;

use crate::slab_store::SlabBacklogRegistry;
use kiseki_chunk::slab::SlabStore;

/// Configuration for the compactor task.
#[derive(Clone, Debug)]
pub struct CompactorCfg {
    /// Pool name the compactor migrates from (must be a `Replication`
    /// pool with `requires_migration = true`).
    pub pool: String,
    /// Sweep cadence. The default `5 s` matches ADR-048's 30 s
    /// candidate-age cap — a lower sweep cadence reduces tail
    /// latency between a chunk landing in the hot tier and joining
    /// a slab.
    pub sweep_interval: Duration,
    /// EC shape used to encode flushed slabs (defaults to
    /// `EcStrategy::Ec { data: 4, parity: 2 }` per ADR-024).
    /// EC data-shard count for slabs flushed by this compactor.
    pub data_shards: u16,
    /// EC parity-shard count for slabs flushed by this compactor.
    pub parity_shards: u16,
    /// Namespaces to scan. The compactor doesn't presume a global
    /// view; the caller (runtime) hands in the namespaces whose
    /// compositions might have pending migrations. Empty → no-op.
    pub namespaces: Vec<NamespaceId>,
}

impl CompactorCfg {
    /// In a slab the segments of the audit log could not be told from tenants' chunks, and
    /// what they take is measured (ADR-009 §4).
    fn to_sweep(&self) -> impl Iterator<Item = &NamespaceId> {
        let all = self.namespaces.iter();
        all.filter(|id| **id != NamespaceId::AUDIT_SEGMENTS)
    }
}

/// The shard an object is in; `None` if this node cannot tell now.
pub type ShardOf = dyn Fn(&Composition) -> Option<ShardId> + Send + Sync;

/// Where migrations are logged: in the shard of each object, for its tenant
/// (I-V2). In any other shard nodes would meet one before the object's Create,
/// or after its Delete, and differ.
pub struct MigrationLog<'a, L: LogOps + ?Sized> {
    /// The log.
    pub log: &'a L,
    /// This node's objects.
    pub compositions: &'a CompositionStore,
    /// Finds an object's shard.
    pub shard_of: &'a ShardOf,
}

impl<L: LogOps + ?Sized> MigrationLog<'_, L> {
    /// `I-O6`: nothing is moved while the cluster is in maintenance.
    fn rests(&self) -> bool {
        self.log.maintenance().is_some_and(|m| m.now().all)
    }

    /// Whether the log would refuse a migration of one of these now. Asked before a slab is stored:
    /// without its migrations nothing leads to it.
    fn refuses(&self, ids: impl IntoIterator<Item = CompositionId>) -> bool {
        let Some(mark) = self.log.maintenance() else {
            return false;
        };
        let rows = ids
            .into_iter()
            .filter_map(|id| self.compositions.get(id).ok());
        let mut to = rows.filter_map(|row| Some(((self.shard_of)(&row)?, row.tenant_id)));
        to.any(|(shard, tenant)| mark.refuses(shard, tenant))
    }

    /// Whether the log has it. An object that is gone has nothing to migrate.
    async fn emit(
        &self,
        id: CompositionId,
        pool: &str,
        slab: SlabId,
        entries: &[(u32, u64, u32)],
    ) -> bool {
        let row = match self.compositions.get(id) {
            Ok(row) => row,
            Err(e) => {
                tracing::debug!(comp_id = %id.0, error = %e, "slab: no object to migrate");
                return false;
            }
        };
        let Some(shard) = (self.shard_of)(&row) else {
            tracing::warn!(comp_id = %id.0, "slab: cannot tell the object's shard");
            return false;
        };
        let sent = kiseki_composition::log_bridge::emit_migrate_chunk_locations(
            self.log,
            shard,
            row.tenant_id,
            id,
            row.hashed_key,
            pool,
            slab,
            entries,
        );
        if let Err(e) = sent.await {
            tracing::warn!(
                comp_id = %id.0,
                shard_id = %shard.0,
                error = %e,
                "slab: migration not logged",
            );
            return false;
        }
        true
    }
}

/// One pass of the compactor's main loop, split out so the runtime
/// task wrapper can be tested without spawning tokio tasks.
pub async fn run_one_pass<L>(
    cfg: &CompactorCfg,
    local_chunks: &Arc<dyn AsyncChunkOps>,
    slab_store: &dyn SlabStore,
    log: &MigrationLog<'_, L>,
    backlog: Arc<parking_lot::Mutex<kiseki_chunk::slab::SlabBacklog>>,
) -> usize
where
    L: LogOps + ?Sized,
{
    use std::time::Instant;
    if log.rests() {
        return 0;
    }
    let mut migrated_chunks: usize = 0;
    let mut builder = SlabBuilder::new();
    // Per-composition map of (chunk_idx, chunk_id) staged in the
    // current slab, so we can emit MigrateChunkLocations addressed
    // at each composition on flush.
    let mut staged_by_comp: std::collections::HashMap<
        kiseki_common::ids::CompositionId,
        Vec<(u32, u64, u32, ChunkId)>,
    > = std::collections::HashMap::new();
    let mut staged_total_offset: u64 = 0;

    for ns_id in cfg.to_sweep() {
        let comps = log.compositions.list_namespace_compositions(*ns_id);
        for comp in comps {
            if log.refuses([comp.id]) {
                continue;
            }
            for (idx, cid) in comp.chunks.iter().map(|r| &r.chunk_id).enumerate() {
                let loc = comp.location_for(idx);
                let is_hot_in_pool = matches!(
                    loc,
                    ChunkRefLocation::Hot { ref pool_name } if pool_name == &cfg.pool
                );
                // When `chunk_locations` is empty (the pre-amendment
                // sentinel), every chunk is implicit Hot in the pool
                // the composition was created in. We can't tell that
                // pool from the composition record without an extra
                // lookup, so treat empty-vec compositions as
                // candidates iff the caller-named pool is the only
                // migration-eligible pool on this shard (the common
                // case for a single replicated bench pool).
                let implicit_hot = comp.chunk_locations.is_empty();
                if !(is_hot_in_pool || implicit_hot) {
                    continue;
                }
                // Fetch the chunk's bytes from the local hot tier.
                // A failure (the local node doesn't hold it — peer-
                // only chunk) skips it; another node's compactor
                // will pick it up on its sweep.
                let original_len = match local_chunks.refcount(cid).await {
                    Ok(_n) => None, // placeholder; we read full bytes below
                    Err(_) => continue,
                };
                // Pack the full Envelope (not just ciphertext) so the
                // gateway's cold-path read can deserialise + open
                // without needing the original chunk-level crypto
                // metadata to live elsewhere. Same pattern the
                // small_store inline path uses (`serde_json::to_vec(&env)`).
                let env = match local_chunks.read_chunk(cid, original_len).await {
                    Ok(env) => env,
                    Err(_) => continue,
                };
                let bytes = match serde_json::to_vec(&env) {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::warn!(?cid, error = %e, "slab compactor: envelope serialise failed");
                        continue;
                    }
                };
                let length = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
                let entry = (idx as u32, staged_total_offset, length, *cid);
                staged_total_offset += u64::from(length);
                staged_by_comp.entry(comp.id).or_default().push(entry);
                builder.push(Instant::now(), *cid, bytes);
                backlog.lock().record(Instant::now());

                if builder.should_flush(Instant::now()) {
                    migrated_chunks += flush_slab(
                        &cfg.pool,
                        cfg.data_shards,
                        cfg.parity_shards,
                        &mut builder,
                        &mut staged_by_comp,
                        slab_store,
                        log,
                    )
                    .await;
                    staged_total_offset = 0;
                    backlog.lock().drain();
                }
            }
        }
    }
    // Time-based flush: if there's anything pending and the oldest
    // entry has aged past the configured timeout, force a flush.
    if builder.chunk_count() > 0 && builder.should_flush(Instant::now()) {
        migrated_chunks += flush_slab(
            &cfg.pool,
            cfg.data_shards,
            cfg.parity_shards,
            &mut builder,
            &mut staged_by_comp,
            slab_store,
            log,
        )
        .await;
        backlog.lock().drain();
    }
    migrated_chunks
}

#[allow(clippy::too_many_arguments)] // hot-path call site; explicit args avoid an extra struct.
async fn flush_slab<L>(
    pool: &str,
    data_shards: u16,
    parity_shards: u16,
    builder: &mut SlabBuilder,
    staged_by_comp: &mut std::collections::HashMap<
        kiseki_common::ids::CompositionId,
        Vec<(u32, u64, u32, ChunkId)>,
    >,
    slab_store: &dyn SlabStore,
    log: &MigrationLog<'_, L>,
) -> usize
where
    L: LogOps + ?Sized,
{
    let drained = builder.drain();
    if drained.is_empty() {
        staged_by_comp.clear();
        return 0;
    }
    if log.refuses(staged_by_comp.keys().copied()) {
        // They are where they were, and a later pass finds them.
        staged_by_comp.clear();
        return 0;
    }
    let chunks_for_encode: Vec<(ChunkId, Vec<u8>)> = drained;
    let (slab, encoded) = match encode_slab(&chunks_for_encode, data_shards, parity_shards) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "slab compactor: encode_slab failed");
            staged_by_comp.clear();
            return 0;
        }
    };
    let slab_id = slab.id;
    let total_chunks = slab.extents.len();
    if let Err(e) = slab_store.put_slab(slab, encoded) {
        tracing::warn!(error = %e, "slab compactor: put_slab failed");
        staged_by_comp.clear();
        return 0;
    }
    // ADR-048 rewrite cross-ref: record `(comp_id, chunk_idx,
    // chunk_id)` per extent so the maintenance pass can identify
    // owners when it rewrites a fragmented slab. Failure here is
    // non-fatal — the slab is durable, the migration deltas below
    // still fire; a missing owner record just means the rewrite
    // pass for this slab won't fan deltas (it'll fall through to
    // the GC path when refcount hits zero).
    let owner_records: Vec<(kiseki_common::ids::CompositionId, u32, ChunkId)> = staged_by_comp
        .iter()
        .flat_map(|(cid, entries)| {
            entries
                .iter()
                .map(move |(idx, _off, _len, chunk_id)| (*cid, *idx, *chunk_id))
        })
        .collect();
    if let Err(e) = slab_store.record_owners(slab_id, &owner_records) {
        tracing::warn!(error = %e, "slab compactor: record_owners failed (maintenance fan disabled)");
    }
    // Emit one MigrateChunkLocations delta per composition that
    // contributed chunks to this slab.
    let drained_staged = std::mem::take(staged_by_comp);
    let mut migrated = 0usize;
    for (comp_id, entries) in drained_staged {
        // Convert to the delta-payload tuple shape.
        let payload_entries: Vec<(u32, u64, u32)> = entries
            .iter()
            .map(|(idx, off, len, _cid)| (*idx, *off, *len))
            .collect();
        if log.emit(comp_id, pool, slab_id, &payload_entries).await {
            migrated += entries.len();
        }
    }
    let _ = total_chunks;
    migrated
}

/// ADR-048 §"Slab GC" — maintenance pass over the slab store.
/// Walks every slab; for each one with `fragmentation_ratio() >
/// rewrite_threshold` (default `0.5`), reconstructs the slab,
/// drops the dead extents, and re-encodes a fresh slab containing
/// only live chunks. Emits per-composition `MigrateChunkLocations`
/// deltas pointing those compositions' chunk_locations at the new
/// slab. Then GCs the old slab (its refcount becomes zero once the
/// MigrateChunkLocations apply lands).
///
/// Returns the number of slabs rewritten in this pass.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)] // direct args avoid a tiny config struct.
pub async fn run_maintenance_pass<L>(
    pool: &str,
    data_shards: u16,
    parity_shards: u16,
    slab_store: &dyn crate::slab_store::SlabStoreMaintainable,
    log: &MigrationLog<'_, L>,
    rewrite_threshold: f64,
) -> usize
where
    L: LogOps + ?Sized,
{
    let mut rewritten = 0usize;
    let refcount_snapshot = match slab_store.refcount_snapshot() {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "slab maintenance: refcount_snapshot failed");
            return 0;
        }
    };
    for (slab_id, extents) in refcount_snapshot {
        if log.rests() {
            break;
        }
        let total: u64 = extents.iter().map(|e| u64::from(e.length)).sum();
        if total == 0 {
            continue;
        }
        let dead: u64 = extents
            .iter()
            .filter(|e| e.refcount == 0)
            .map(|e| u64::from(e.length))
            .sum();
        #[allow(clippy::cast_precision_loss)] // slab byte counts ≤ 64 MiB
        let ratio = dead as f64 / total as f64;
        if ratio < rewrite_threshold {
            continue;
        }
        let owners = slab_store.owners_for(slab_id);
        let owners = owners.iter().flatten().map(|(id, _, _)| *id);
        if log.refuses(owners) {
            continue;
        }
        // Fetch the slab to copy live extents' bytes into the new
        // slab.
        let slab = match slab_store.get_slab(slab_id) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    slab_id = %slab_id.0,
                    error = %e,
                    "slab maintenance: get_slab failed during rewrite",
                );
                continue;
            }
        };
        // Collect (chunk_id, bytes) for every LIVE extent in arrival
        // order — preserved from the old slab so the fresh-slab
        // offsets map deterministically (live_extents[i] in the new
        // slab is at offset Σ length of live_extents[0..i]).
        let mut live_extent_meta: Vec<(kiseki_common::ids::ChunkId, u32)> = Vec::new();
        let mut live_chunks: Vec<(kiseki_common::ids::ChunkId, Vec<u8>)> = Vec::new();
        for e in &slab.extents {
            if e.refcount == 0 {
                continue;
            }
            let start = e.offset as usize;
            let end = start + e.length as usize;
            if end > slab.data.len() {
                continue;
            }
            live_extent_meta.push((e.chunk_id, e.length));
            live_chunks.push((e.chunk_id, slab.data[start..end].to_vec()));
        }
        if live_chunks.is_empty() {
            // Every extent dead — the regular GC path handles this,
            // not the rewrite path.
            continue;
        }
        let (new_slab, encoded) =
            match kiseki_chunk::slab::encode_slab(&live_chunks, data_shards, parity_shards) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(error = %e, "slab maintenance: encode_slab failed");
                    continue;
                }
            };
        let new_slab_id = new_slab.id;
        if let Err(e) = slab_store.put_slab_dyn(new_slab, encoded) {
            tracing::warn!(error = %e, "slab maintenance: put_slab failed");
            continue;
        }
        // ADR-048 §"Slab GC" — look up the owner cross-ref the
        // compactor stamped at original-flush time + emit
        // MigrateChunkLocations against the actual owning
        // compositions. Compute fresh offsets from `live_chunks` in
        // arrival order so the (offset_in_slab, length) tuples
        // point at where each chunk now lives in the rewritten slab.
        let owners = match slab_store.owners_for(slab_id) {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!(
                    slab_id = %slab_id.0,
                    error = %e,
                    "slab maintenance: owners_for failed — rewrite landed without migrate deltas",
                );
                rewritten += 1;
                continue;
            }
        };
        if owners.is_empty() {
            tracing::debug!(
                slab_id = %slab_id.0,
                "slab maintenance: no owner cross-ref recorded — rewrite landed without migrate deltas",
            );
            rewritten += 1;
            continue;
        }
        // Build chunk_id → (new_offset, length) for every chunk in
        // the rewritten slab.
        let mut new_offset_for: std::collections::HashMap<kiseki_common::ids::ChunkId, (u64, u32)> =
            std::collections::HashMap::with_capacity(live_extent_meta.len());
        let mut running: u64 = 0;
        for (cid, len) in &live_extent_meta {
            new_offset_for.insert(*cid, (running, *len));
            running += u64::from(*len);
        }
        // Group surviving owners by composition.
        let mut by_comp: std::collections::HashMap<
            kiseki_common::ids::CompositionId,
            Vec<(u32, u64, u32)>,
        > = std::collections::HashMap::new();
        for (comp_id, chunk_idx, chunk_id) in &owners {
            if let Some((off, len)) = new_offset_for.get(chunk_id) {
                by_comp
                    .entry(*comp_id)
                    .or_default()
                    .push((*chunk_idx, *off, *len));
            }
        }
        // Record the owner cross-ref on the rewritten slab so a
        // future rewrite pass against the new slab can find the
        // same compositions.
        let new_owner_records: Vec<(
            kiseki_common::ids::CompositionId,
            u32,
            kiseki_common::ids::ChunkId,
        )> = owners
            .iter()
            .filter(|(_c, _i, cid)| new_offset_for.contains_key(cid))
            .copied()
            .collect();
        if let Err(e) = slab_store.record_owners(new_slab_id, &new_owner_records) {
            tracing::warn!(
                error = %e,
                new_slab_id = %new_slab_id.0,
                "slab maintenance: record_owners failed for rewritten slab",
            );
        }
        for (comp_id, entries) in by_comp {
            log.emit(comp_id, pool, new_slab_id, &entries).await;
        }
        rewritten += 1;
    }
    rewritten
}

/// Spawn the per-shard compactor as a tokio task. Holds an Arc to
/// every collaborator; exits when any of them is dropped (the
/// inner `Weak` upgrade returns `None`).
pub fn spawn(
    cfg: CompactorCfg,
    compositions: Arc<CompositionStore>,
    local_chunks: Arc<dyn AsyncChunkOps>,
    slab_store: Arc<dyn SlabStore>,
    log: Arc<dyn LogOps + Send + Sync>,
    shard_of: Arc<ShardOf>,
    backlog_registry: Arc<SlabBacklogRegistry>,
) {
    let pool = cfg.pool.clone();
    let backlog = backlog_registry.get_or_insert(&pool);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(cfg.sweep_interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let migrated = run_one_pass(
                &cfg,
                &local_chunks,
                slab_store.as_ref(),
                &MigrationLog {
                    log: log.as_ref(),
                    compositions: &compositions,
                    shard_of: shard_of.as_ref(),
                },
                Arc::clone(&backlog),
            )
            .await;
            if migrated > 0 {
                tracing::info!(
                    pool = %cfg.pool,
                    migrated_chunks = migrated,
                    "slab compactor: pass complete",
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_common::ids::{NodeId, OrgId, SequenceNumber};
    use kiseki_composition::log_bridge::build_chunk_and_delta_request;
    use kiseki_log::delta::OperationType;
    use kiseki_log::shard::ShardConfig;
    use kiseki_log::traits::ReadDeltasRequest;
    use kiseki_log::MemShardStore;

    #[test]
    fn the_audit_logs_segments_stay_out_of_slabs() {
        let ns = NamespaceId(uuid::Uuid::from_u128(5));
        let cfg = CompactorCfg {
            pool: "hot".into(),
            sweep_interval: Duration::from_secs(5),
            data_shards: 4,
            parity_shards: 2,
            namespaces: vec![NamespaceId::AUDIT_SEGMENTS, ns],
        };
        assert_eq!(cfg.to_sweep().collect::<Vec<_>>(), [&ns]);
    }

    /// @lemma I-V2. A migration follows the object's Create in one shard, for
    /// the object's tenant. Before, every one was logged in shard 1 for
    /// tenant 1, whatever the object.
    #[tokio::test]
    async fn a_migration_is_in_the_objects_shard() {
        let (log, store, id) = one_object().await;
        let (tenant, key) = (OrgId(uuid::Uuid::from_u128(7)), [0x90; 32]);
        let shard_of = |row: &Composition| Some(shard(if row.hashed_key < half() { 1 } else { 2 }));
        let migrations = MigrationLog {
            log: &log,
            compositions: &store,
            shard_of: &shard_of,
        };
        let slab = SlabId(uuid::Uuid::from_u128(3));
        assert!(migrations.emit(id, "hot", slab, &[]).await);
        // Nothing is said about an object that is gone.
        let gone = CompositionId(uuid::Uuid::from_u128(10));
        assert!(!migrations.emit(gone, "hot", slab, &[]).await);

        let entries = |n| {
            log.read_deltas(ReadDeltasRequest {
                shard_id: shard(n),
                from: SequenceNumber(1),
                to: SequenceNumber(10),
            })
        };
        assert_eq!(entries(1).await.unwrap().len(), 0);
        let there = entries(2).await.unwrap();
        let [_, migration] = there.as_slice() else {
            panic!("{there:?}");
        };
        let header = &migration.header;
        assert_eq!(header.operation, OperationType::MigrateChunkLocations);
        assert_eq!((header.hashed_key, header.tenant_id), (key, tenant));
    }

    fn shard(n: u128) -> ShardId {
        ShardId(uuid::Uuid::from_u128(n))
    }

    fn half() -> [u8; 32] {
        let mut half = [0; 32];
        half[0] = 0x80;
        half
    }

    /// Two shards, and an object in the second one.
    async fn one_object() -> (MemShardStore, Arc<CompositionStore>, CompositionId) {
        let tenant = OrgId(uuid::Uuid::from_u128(7));
        let ns = NamespaceId(uuid::Uuid::from_u128(5));
        let id = CompositionId(uuid::Uuid::from_u128(9));
        let key = [0x90; 32];
        let half = half();

        let log = MemShardStore::new();
        for (n, start, end) in [(1, [0; 32], half), (2, half, [0xff; 32])] {
            log.create_shard(shard(n), tenant, NodeId(1), ShardConfig::default());
            log.update_shard_range(shard(n), start, end);
        }
        let create =
            kiseki_composition::encode_composition_create_payload(id, ns, 0, None, &[], None);
        let operation = OperationType::Create;
        let create =
            build_chunk_and_delta_request(shard(2), tenant, operation, key, vec![], create, vec![]);
        log.append_chunk_and_delta(create).await.unwrap();

        let store = Arc::new(CompositionStore::new());
        store.add_namespace(kiseki_composition::namespace::Namespace {
            id: ns,
            tenant_id: tenant,
            shard_id: shard(1),
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),
            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });
        let mut hydrator =
            kiseki_composition::CompositionHydrator::new(Arc::clone(&store), shard(2));
        assert_eq!(hydrator.poll(&log).await, 1);

        (log, store, id)
    }

    /// What the maintenance pass sees: one slab, of which half is dead, and whose it is.
    struct Fragmented(
        kiseki_chunk::slab::Slab,
        CompositionId,
        parking_lot::Mutex<usize>,
    );

    impl crate::slab_store::SlabStoreMaintainable for Fragmented {
        fn refcount_snapshot(
            &self,
        ) -> Result<Vec<(SlabId, Vec<kiseki_chunk::slab::SlabExtent>)>, kiseki_chunk::ChunkError>
        {
            Ok(vec![(self.0.id, self.0.extents.clone())])
        }
        fn get_slab(
            &self,
            _: SlabId,
        ) -> Result<kiseki_chunk::slab::Slab, kiseki_chunk::ChunkError> {
            Ok(self.0.clone())
        }
        fn put_slab_dyn(
            &self,
            _: kiseki_chunk::slab::Slab,
            _: kiseki_chunk::EcEncoded,
        ) -> Result<(), kiseki_chunk::ChunkError> {
            *self.2.lock() += 1;
            Ok(())
        }
        fn owners_for(
            &self,
            _: SlabId,
        ) -> Result<Vec<(CompositionId, u32, ChunkId)>, kiseki_chunk::ChunkError> {
            Ok(vec![(self.1, 0, self.0.extents[0].chunk_id)])
        }
        fn record_owners(
            &self,
            _: SlabId,
            _: &[(CompositionId, u32, ChunkId)],
        ) -> Result<(), kiseki_chunk::ChunkError> {
            Ok(())
        }
    }

    /// `I-O6`, ADR-025 W3: no slab is stored whose migrations the log would refuse. Nothing would
    /// lead to it, and the next pass would store another one.
    #[tokio::test]
    async fn no_slab_is_stored_in_maintenance() {
        let (log, store, id) = one_object().await;
        let shard_of = |_: &Composition| Some(shard(2));
        let migrations = MigrationLog {
            log: &log,
            compositions: &store,
            shard_of: &shard_of,
        };
        let chunk = |n| ChunkId([n; 32]);
        let chunks = [(chunk(1), vec![1; 8]), (chunk(2), vec![2; 8])];
        let (mut slab, _) = encode_slab(&chunks, 4, 2).unwrap();
        slab.extents[1].refcount = 0;
        let fragmented = Fragmented(slab, id, parking_lot::Mutex::default());
        let mark = log.maintenance().unwrap();
        let set = |all, shards: &[ShardId]| {
            let shards = shards.iter().map(|s| s.0).collect();
            mark.set(kiseki_log::maintenance::InMaintenance { all, shards });
        };
        for (all, shards, stored) in [
            (true, vec![], 0),
            (false, vec![shard(2)], 0),
            (false, vec![shard(1)], 1),
        ] {
            set(all, &shards);
            let slabs = kiseki_chunk::slab::InMemorySlabStore::new();
            let mut builder = SlabBuilder::new();
            builder.push(std::time::Instant::now(), chunk(1), vec![1; 8]);
            let mut staged = std::collections::HashMap::from([(id, vec![(0, 0, 8, chunk(1))])]);
            flush_slab("hot", 4, 2, &mut builder, &mut staged, &slabs, &migrations).await;
            assert_eq!(slabs.slab_ids().len(), stored);
            assert!(staged.is_empty() && builder.chunk_count() == 0);
            run_maintenance_pass("hot", 4, 2, &fragmented, &migrations, 0.5).await;
            assert_eq!(*fragmented.2.lock(), stored);
        }
    }
}
