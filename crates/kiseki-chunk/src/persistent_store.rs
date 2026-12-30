//! Persistent chunk store — wraps `ChunkStore` + `DeviceBackend`.
//!
//! Chunk ciphertext stored on raw block devices (or file-backed for
//! VMs/CI). Chunk metadata (refcount, holds, envelope meta) lives in
//! a fjall-backed write-through cache (ADR-022 rev-4): in-memory
//! `Mutex<HashMap>` for O(1) reads, [`FjallMetaStore`] as the WAL.
//!
//! Pools sit in a [`DashMap`] for sharded concurrent reads on the
//! `pools.get(pool)` durability-strategy lookup that runs once per
//! `write_chunk`; admin mutations rewrite a small `pools.json` file.
//!
//! Per ADR-029: bitmap allocator, per-extent CRC32, crash-safe writes.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

use dashmap::DashMap;
use kiseki_block::file::FileBackedDevice;
use kiseki_block::{
    Corrected, DeviceBackend, DevicePool, DeviceUsage, Extent, Place, PlaceState, StorageTier,
    MAX_EXTENT_PAYLOAD_BYTES,
};
use kiseki_common::ids::ChunkId;
use kiseki_common::locks::LockOrDie;
use kiseki_crypto::envelope::Envelope;

use crate::error::ChunkError;
use crate::persistent::encoding::{ChunkRecord, FragmentRecord};
use crate::persistent::FjallMetaStore;
use crate::pool::AffinityPool;
use crate::reclaim_fence_kernel::can_gc_chunk_with_hold;
mod evacuate;
mod keep;

pub use evacuate::{DeviceError, DeviceId, Emptied, Evacuator, Forgot, Left, OnIt, Pass, Step};

use crate::store::{
    ChunkOps, FragmentSet, OnDevice, SealedUnder, SegmentPart, StoredSet, AUDIT_SEGMENTS,
    WHOLE_COPY,
};

/// `data + parity` are two `u8`s (`EcStrategy::Ec`).
const MAX_FRAGMENT_INDEX: u32 = 2 * u8::MAX as u32;

/// Compile-time assertion: `ChunkId` must be exactly 32 bytes.
const _: () = assert!(std::mem::size_of::<ChunkId>() == 32);

/// In-memory chunk entry for the persistent store. The `record`
/// holds the durable metadata; `extents` is a derived view of the
/// extent layout (rebuilt from `record.extent_offset` +
/// `record.extra_extents`) so the read path doesn't reparse on every
/// call.
struct ChunkEntry {
    record: ChunkRecord,
    /// All extents holding this chunk's ciphertext, in order.
    /// `extents[0]` is the legacy single extent; for chunks that
    /// exceed the per-extent cap, additional extents follow.
    extents: Vec<Extent>,
}

impl ChunkEntry {
    /// The dedup record of a node that wrote an EC chunk
    /// (`register_ec_chunk`): the bytes are in fragments, here or elsewhere.
    fn is_without_bytes(&self) -> bool {
        self.extents.is_empty() && self.record.data_bytes > 0
    }
}

/// On-disk path for the small per-pool config (rare admin
/// mutations). Sibling of the fjall meta directory.
fn pools_path_for(meta_dir: &Path) -> std::path::PathBuf {
    meta_dir.parent().map_or_else(
        || std::path::PathBuf::from("pools.json"),
        |p| p.join("pools.json"),
    )
}

/// Persistent chunk store — in-memory index + fjall WAL + device
/// backend for data.
pub struct PersistentChunkStore {
    /// In-memory index: `chunk_id` → metadata + extents. Source of
    /// truth on the hot read path; [`FjallMetaStore`] is the
    /// write-through WAL behind it.
    chunks: Mutex<HashMap<ChunkId, ChunkEntry>>,
    /// EC fragment index: `(chunk_id, fragment_index)` → metadata +
    /// extent. Used by EC X+Y mode (`defaults_for(>=6)` selects
    /// EC 4+2). Replication-N writes go through `chunks` instead.
    /// Discovered missing 2026-05-02 — local repro of the GCP perf
    /// cluster's "quorum lost: only 1/4 replicas acked" — every EC
    /// fragment with `fragment_index > 0` returned `Status::unavailable`
    /// because the inherited default trait impl returned
    /// `Io("write_fragment not implemented")`.
    /// More than one if the content was stored again after a rotation of the
    /// system key ([`FragmentSet`]).
    fragments: Mutex<HashMap<(ChunkId, u32), Vec<FragmentRecord>>>,
    /// The whole copies and fragments of the audit log's segments. One that is gone stays until
    /// they are counted.
    segments: Mutex<HashSet<SegmentPart>>,
    /// Pools — `DashMap` for sharded concurrent reads. The
    /// `pools.get(pool)` durability-strategy lookup runs once per
    /// `write_chunk`; the previous `Mutex<HashMap>` serialized every
    /// fabric writer through one global lock. Persisted to the
    /// small `pools.json` file (rewritten only on rare admin
    /// mutations, not on the chunk write path).
    pools: DashMap<String, AffinityPool>,
    /// Cached snapshot of `pools` for the chunk-write hot path. The
    /// gateway's `select_pool_for_write` runs on every PUT and needs
    /// a `&[AffinityPool]`; the previous implementation cloned every
    /// `DashMap` entry per op (~5% of single-thread PUT time at 4 KiB
    /// in the 2026-06-03 flamegraph). The `ArcSwap` holds an
    /// `Arc<Vec<AffinityPool>>` that's rebuilt only on admin
    /// mutations (`add_pool`, `add_device`, `remove_device`,
    /// `set_pool_durability`, `set_pool_threshold`) — reads on the
    /// hot path are a single atomic load + Arc bump.
    pools_snapshot: arc_swap::ArcSwap<Vec<AffinityPool>>,
    /// Device backend for chunk data storage.
    device: std::sync::Arc<dyn DeviceBackend>,
    /// The devices behind it.
    pool: std::sync::Arc<DevicePool>,
    /// Whether one of its devices was gone when it was opened.
    lacks_a_device: bool,
    /// What was recorded with a part on such a device. Changed by who has
    /// [`Self::one_at_a_time`].
    away: Mutex<HashMap<ChunkId, Away>>,
    /// Fjall-backed metadata WAL. Writes are O(1) per record (one
    /// `WriteBatch::commit`) regardless of store size — the
    /// pre-rev-4 JSON `save_meta` rewrote every record on every
    /// mutation, capping the in-process-persistent floor at the
    /// JSON-serialise + fsync rate.
    meta: FjallMetaStore,
    /// Path to the small JSON file holding pool config. Mutated
    /// only on admin commands (`add_pool` / `add_device` /
    /// `set_pool_durability`); never on the chunk write path. Kept
    /// out of fjall because the LSM compaction overhead would
    /// dominate the actual op cost for a 10-entry table.
    pools_path: std::path::PathBuf,
    /// Optional `kiseki_chunk_persistent_write_phase_duration_seconds
    /// {phase}` histogram. Phases observed in `write_chunk`:
    /// `dedup_check`, `extent_io`, `save_meta`, `device_sync`.
    /// The `save_meta` label is retained for dashboard continuity
    /// post-rev-4; it now measures the fjall record-put round trip
    /// (microseconds) instead of the JSON rewrite (milliseconds).
    /// `None` for tests + library users without metrics.
    write_phase_metric: std::sync::RwLock<Option<std::sync::Arc<prometheus::HistogramVec>>>,
    /// When true (default), every `write_chunk` calls `device.sync()`
    /// inline before returning AND the fjall meta write commits with
    /// `PersistMode::SyncAll`. When false, both are deferred to a
    /// caller-driven `flush()` (typically a periodic background
    /// task wired by the runtime). Group-commit mode unblocks
    /// concurrent writers — per-write fsync was serializing fabric
    /// receivers through the kernel sync, capping parallel
    /// throughput at ~1× even with multiple concurrent peers.
    ///
    /// **Crash safety**: with `sync_per_write=false`, a single-node
    /// power loss can drop up to one flush-interval of writes from
    /// THIS node's disk. Cross-node durability is preserved by the
    /// Raft replication factor (every chunk lands on N peers' page
    /// caches before the leader acks); the under-replication scrub
    /// re-replicates anything the failed node lost when it returns.
    /// This is the standard async-replication tradeoff used by
    /// Cassandra, Kafka, etc.
    sync_per_write: std::sync::atomic::AtomicBool,
    /// One record is changed by one caller at a time, from what it is in
    /// memory to what is stored: see [`Self::one_at_a_time`].
    changing: [Mutex<()>; CHANGING],
    /// Space whose record is gone, but maybe not from the disk yet.
    released: Released,
    shared_flush: std::sync::Arc<crate::shared_flush::SharedFlush>,
}

/// The records of a chunk that is not served, because a device is gone.
#[derive(Default)]
struct Away {
    /// Its extents are those on the devices that are there.
    chunk: Option<ChunkEntry>,
    fragments: Vec<FragmentRecord>,
}

/// What a set of fragment `index` is known by.
fn part_of(record: &FragmentRecord) -> (u32, FragmentSet) {
    (record.fragment_index, record.auth_tag)
}

/// More than the writers of one node, so that they seldom meet.
const CHANGING: usize = 64;

type Released = std::sync::Arc<Mutex<Vec<Extent>>>;

/// Makes durable what a [`PersistentChunkStore`] was told, without its lock.
#[derive(Clone)]
pub struct ChunkFlusher {
    device: std::sync::Arc<dyn DeviceBackend>,
    meta: crate::persistent::FjallMetaFlusher,
    released: Released,
    shared: std::sync::Arc<crate::shared_flush::SharedFlush>,
}

impl ChunkFlusher {
    /// Data first, so that a record that is on the disk has its data there. A
    /// record that comes in between can still be there without: its read fails.
    ///
    /// Then the space that was released is free: from here on no power loss
    /// brings back the record that names it (I-C8).
    ///
    /// Callers at the same time share one: every client that asks for its data
    /// to be durable comes here, and a sync takes milliseconds.
    ///
    /// # Errors
    /// Returns `ChunkError` if the device or the record store cannot sync.
    pub fn flush(&self) -> Result<(), ChunkError> {
        self.shared.run(|| self.flush_now())
    }

    fn flush_now(&self) -> Result<(), ChunkError> {
        let gone = std::mem::take(&mut *self.released.lock().lock_or_die("chunk.released"));
        let synced = self
            .device
            .sync()
            .map_err(|e| ChunkError::Io(e.to_string()));
        if let Err(e) = synced.and_then(|()| self.meta.flush()) {
            let mut released = self.released.lock().lock_or_die("chunk.released");
            released.extend(gone);
            return Err(e);
        }
        free_all(&*self.device, &gone);
        Ok(())
    }
}

/// Whether the sweep may take the chunk of this record out.
fn can_gc(record: &ChunkRecord) -> bool {
    can_gc_chunk_with_hold(record.refcount, !record.retention_holds.is_empty())
}

fn free_all(device: &dyn DeviceBackend, extents: &[Extent]) {
    for extent in extents {
        if let Err(e) = device.free(extent) {
            tracing::warn!(offset = extent.offset, error = %e, "chunk space not freed");
        }
    }
}

/// Load the pools-config JSON if present. Missing file → empty map
/// (fresh init, or old data dir with no admin mutations yet).
fn load_pools(path: &Path) -> Result<DashMap<String, AffinityPool>, ChunkError> {
    if !path.exists() {
        return Ok(DashMap::new());
    }
    let data = std::fs::read_to_string(path).map_err(|e| ChunkError::Io(e.to_string()))?;
    if data.trim().is_empty() {
        return Ok(DashMap::new());
    }
    let pools: Vec<AffinityPool> = serde_json::from_str(&data)
        .map_err(|e| ChunkError::Io(format!("pools config parse: {e}")))?;
    let map = DashMap::new();
    for pool in pools {
        map.insert(pool.name.clone(), pool);
    }
    Ok(map)
}

/// Persist the pool config — atomic write+rename. Only called on
/// admin mutations (`add_pool`, `add_device`, `remove_device`,
/// `set_pool_durability`).
fn save_pools(path: &Path, pools: &DashMap<String, AffinityPool>) -> Result<(), ChunkError> {
    let snapshot: Vec<AffinityPool> = pools.iter().map(|e| e.value().clone()).collect();
    let json = serde_json::to_string(&snapshot).map_err(|e| ChunkError::Io(e.to_string()))?;
    let tmp_path = path.with_extension("tmp");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| ChunkError::Io(e.to_string()))?;
    }
    std::fs::write(&tmp_path, json).map_err(|e| ChunkError::Io(e.to_string()))?;
    std::fs::rename(&tmp_path, path).map_err(|e| ChunkError::Io(e.to_string()))?;
    Ok(())
}

/// Gives each device its place, and writes down the new ones.
fn place_devices(
    meta: &FjallMetaStore,
    any_records: bool,
    devices: Vec<Result<std::sync::Arc<dyn DeviceBackend>, String>>,
) -> Result<DevicePool, ChunkError> {
    let wrong = |why: String| ChunkError::Io(format!("chunk devices: {why}"));
    let known = meta.devices()?;
    let (mut found, mut closed) = (Vec::new(), Vec::new());
    for device in devices {
        match device {
            Ok(device) => found.push(device),
            Err(why) => closed.push(why),
        }
    }
    let closed = closed.join("; ");
    // As long as nothing is written down, nobody knows which places there are.
    if !closed.is_empty() && known.is_empty() {
        return Err(wrong(closed));
    }
    if found.is_empty() {
        let n = known.len();
        return Err(wrong(format!(
            "none of the {n} devices of this store is there ({closed}). If they are lost, \
             give the node a new, empty one. A node of a cluster stores its chunks there again \
             from the others",
        )));
    }
    if !closed.is_empty() {
        tracing::error!(error = %closed, "chunk store: going on without a device");
    }
    // A store without a list is from before there was one, or new.
    if !(known.is_empty() && any_records) {
        let holds_data = |d: &&std::sync::Arc<dyn DeviceBackend>| {
            d.capacity().0 > 0 && known.iter().all(|p| p.device_id != d.device_id())
        };
        if let Some(device) = found.iter().find(holds_data) {
            return Err(wrong(format!(
                "device {} holds data, and this store has never had it (the log says which path \
                 it has). Either the records at the metadata path are gone or those of another \
                 store (is it mounted?), or the device is another node's. Only if nothing on it \
                 is needed: overwrite the first 4 KiB of a raw device, or delete a data.dev file",
                uuid::Uuid::from_bytes(device.device_id()),
            )));
        }
    }
    let removed = |p: &&Place| p.state == PlaceState::Removed;
    for place in known.iter().filter(removed) {
        if found.iter().any(|d| d.device_id() == place.device_id) {
            tracing::warn!(
                device = %uuid::Uuid::from_bytes(place.device_id),
                "chunk store: this device was given up, and is not used. Take its path out of \
                 the list, or overwrite its first 4 KiB to make a new device of it",
            );
        }
    }
    let pool = DevicePool::placed(&known, found).map_err(|e| wrong(e.to_string()))?;
    if !pool.device_breakdown().iter().any(|d| d.takes_data) {
        tracing::error!("chunk store: no device takes data, so every write fails");
    }
    let places = pool.places();
    if places != known {
        meta.put_devices(&places)?;
    }
    for place in pool.away() {
        tracing::error!(
            device = %uuid::Uuid::from_bytes(place.device_id),
            bytes = place.bytes,
            "chunk store: this device is gone. Its place is kept",
        );
    }
    Ok(pool)
}

impl PersistentChunkStore {
    /// Initialize a new persistent chunk store.
    ///
    /// - `device_path`: path to the block device or file for chunk data.
    /// - `meta_path`: path to the **directory** holding the fjall meta
    ///   keyspace (ADR-022 rev-4). Pre-rev-4 callers passed a `*.json`
    ///   file path; the new layout is a sibling directory without an
    ///   extension. The runtime writes a `pools.json` next to it for
    ///   the small admin-rate pool config.
    /// - `device_size`: total device size in bytes.
    pub fn init(
        device_path: &Path,
        meta_path: &Path,
        device_size: u64,
    ) -> Result<Self, ChunkError> {
        let device = FileBackedDevice::init(device_path, device_size)
            .map_err(|e| ChunkError::Io(e.to_string()))?;
        Self::from_device(std::sync::Arc::new(device), meta_path)
    }

    /// Open an existing persistent chunk store. Hydrates the
    /// in-memory caches from the fjall WAL.
    pub fn open(device_path: &Path, meta_path: &Path) -> Result<Self, ChunkError> {
        let device =
            FileBackedDevice::open(device_path).map_err(|e| ChunkError::Io(e.to_string()))?;
        Self::from_device(std::sync::Arc::new(device), meta_path)
    }

    /// Rebuild the cached `pools_snapshot` from the `DashMap`. Call
    /// after every mutation that adds/removes/modifies a pool entry.
    /// Cheap (single `Vec` allocation + N pool clones; N≈10) compared
    /// to the per-PUT cost the cache is replacing.
    ///
    /// **Deliberately NOT called from the chunk-write hot path.**
    /// `write_chunk` updates `used_bytes` on the `DashMap` entry per
    /// PUT for admin observability (Prometheus
    /// `kiseki_chunk_pool_used_bytes` gauge); refreshing the snapshot
    /// per PUT would defeat the cache. The snapshot's `used_bytes`
    /// is therefore stale between admin mutations — acceptable
    /// because (a) pools are TB-scale and per-PUT byte skew is tiny,
    /// and (b) capacity backpressure runs via the dedicated
    /// soft/hard-limit threshold checks (ADR-024 amendment), not via
    /// `select_pool_for_write`'s `has_capacity()` gate. The gate's
    /// only role is to drop the "no capacity anywhere" pool from the
    /// candidate set — a state operators long since responded to via
    /// emergency-reduction.
    fn refresh_pools_snapshot(&self) {
        let snapshot: Vec<AffinityPool> = self.pools.iter().map(|e| e.value().clone()).collect();
        self.pools_snapshot.store(std::sync::Arc::new(snapshot));
    }

    /// Build a chunk store around a pre-opened device backend.
    ///
    /// This is the injection point for the GH #39 `io_uring` backend
    /// (and any future `DeviceBackend` impls): the runtime resolves
    /// the device via [`kiseki_block::open_or_init_device`] (which
    /// reads `KISEKI_IO_URING` and picks `UringFileBackedDevice` vs
    /// `FileBackedDevice`) and hands the resulting `Arc<dyn
    /// DeviceBackend>` to this constructor.
    ///
    /// The fjall meta WAL and `pools.json` are loaded from
    /// `meta_path` exactly like [`Self::open`]; only the device
    /// construction differs. If the meta directory is empty (fresh
    /// device), the chunk + fragment indexes start empty and hydrate
    /// records on first write.
    ///
    /// Kept additive — [`Self::init`] and [`Self::open`] retain
    /// their existing signatures and behavior (per GH #39 follow-up
    /// scope: "DO NOT touch other crates" / "additive only").
    ///
    /// # Errors
    /// Returns [`ChunkError::Io`] if the fjall keyspace fails to
    /// open or `pools.json` exists but is malformed.
    pub fn from_device(
        device: std::sync::Arc<dyn DeviceBackend>,
        meta_path: &Path,
    ) -> Result<Self, ChunkError> {
        Self::from_devices(vec![Ok(device)], meta_path)
    }

    /// The same for several devices, each open or with why it is not.
    ///
    /// The store writes down which devices it has (I-C8). At the next start each
    /// has the place that it had, whatever the order they are given in, and new
    /// ones come after them. If one is gone, the store opens without the chunks
    /// that have a part there, so that they are repaired from other nodes
    /// (I-D1). Their records are kept: they are back when the device is.
    ///
    /// # Errors
    /// As for [`Self::from_device`], and if this cannot be the store of these
    /// devices: one of them holds data that no record can name, one is another
    /// size, or one does not open and there is no list yet.
    pub fn from_devices(
        devices: Vec<Result<std::sync::Arc<dyn DeviceBackend>, String>>,
        meta_path: &Path,
    ) -> Result<Self, ChunkError> {
        if let Some(parent) = meta_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| ChunkError::Io(e.to_string()))?;
        }
        let meta = FjallMetaStore::open(meta_path)?;
        let pools_path = pools_path_for(meta_path);
        let pools = load_pools(&pools_path)?;
        let (chunk_records, fragment_records) = (meta.iter_chunks()?, meta.iter_fragments()?);

        let any_records = !chunk_records.is_empty() || !fragment_records.is_empty();
        let pool = std::sync::Arc::new(place_devices(&meta, any_records, devices)?);
        let of_chunks = chunk_records.iter().flat_map(ChunkRecord::extents);
        let of_fragments = fragment_records.iter().map(FragmentRecord::extent);
        let given_up = |e: &Extent| {
            let state = pool.shown(&pool.device_of(e)).map(|s| s.place.state);
            state == Some(PlaceState::Removed)
        };
        if of_chunks.chain(of_fragments).any(|e| given_up(&e)) {
            let why = "chunk devices: records name a device that was given up as empty";
            return Err(ChunkError::Io(why.into()));
        }

        // Hydrate the caches — empty on a fresh keyspace.
        let mut in_use: Vec<Extent> = Vec::new();
        let mut away: HashMap<ChunkId, Away> = HashMap::new();
        let mut chunk_map = HashMap::new();
        for record in chunk_records {
            let id = ChunkId(record.chunk_id);
            let mut extents = record.extents();
            let parts = extents.len();
            // Also what is left of a chunk stays in use: it is whole again
            // when the device is back.
            extents.retain(|e| pool.has(e));
            in_use.extend_from_slice(&extents);
            let whole = extents.len() == parts;
            let entry = ChunkEntry { record, extents };
            if whole {
                chunk_map.insert(id, entry);
            } else {
                away.entry(id).or_default().chunk = Some(entry);
            }
        }
        let mut frag_map: HashMap<_, Vec<FragmentRecord>> = HashMap::new();
        for record in fragment_records {
            let id = ChunkId(record.chunk_id);
            let (index, extent) = (record.fragment_index, record.extent());
            if pool.has(&extent) {
                in_use.push(extent);
                frag_map.entry((id, index)).or_default().push(record);
            } else {
                let of_chunk = away.entry(id).or_default();
                of_chunk.fragments.push(record);
            }
        }
        if !away.is_empty() {
            tracing::error!(
                chunks = away.len(),
                "chunk store: these had a part on a device that is gone",
            );
        }

        // I-C8: the space map on the device is as old as its last sync, and
        // the records can be newer. A record that was removed must be gone from
        // the disk before its space is free.
        meta.flush()?;
        let corrected = pool.keep_only(&in_use);
        if corrected != Corrected::default() {
            tracing::warn!(
                taken = corrected.taken,
                freed = corrected.freed,
                "chunk store: the device's space map was not that of its records (blocks)",
            );
        }

        let whole = chunk_map
            .iter()
            .filter(|(_, c)| !c.extents.is_empty() && is_segment(&c.record.pool_name));
        let mut segments: HashSet<_> = whole.map(|(id, _)| (*id, None)).collect();
        let pieces = frag_map.iter();
        let pieces = pieces.filter(|(_, f)| f.iter().any(|f| is_segment(&f.pool_name)));
        segments.extend(pieces.map(|((id, index), _)| (*id, Some(*index))));

        let initial_snapshot: Vec<AffinityPool> = pools.iter().map(|e| e.value().clone()).collect();
        Ok(Self {
            chunks: Mutex::new(chunk_map),
            fragments: Mutex::new(frag_map),
            segments: Mutex::new(segments),
            pools,
            pools_snapshot: arc_swap::ArcSwap::from_pointee(initial_snapshot),
            lacks_a_device: !pool.away().is_empty(),
            away: Mutex::new(away),
            device: std::sync::Arc::clone(&pool).into_backend(),
            pool,
            meta,
            pools_path,
            write_phase_metric: std::sync::RwLock::new(None),
            sync_per_write: std::sync::atomic::AtomicBool::new(true),
            changing: [const { Mutex::new(()) }; CHANGING],
            released: Released::default(),
            shared_flush: std::sync::Arc::default(),
        })
    }

    /// Attach the per-phase write-duration histogram. Once set, every
    /// `write_chunk` records its `dedup_check`, `extent_io`,
    /// `save_meta`, and `device_sync` phase latencies on
    /// `kiseki_chunk_persistent_write_phase_duration_seconds{phase}`.
    /// Without this, the histogram registers but never observes — the
    /// 2026-05-04 perf sweep saw the same trap multiple times.
    pub fn set_write_phase_metric(&self, metric: std::sync::Arc<prometheus::HistogramVec>) {
        if let Ok(mut g) = self.write_phase_metric.write() {
            *g = Some(metric);
        }
    }

    fn observe_write_phase(&self, phase: &str, dur: std::time::Duration) {
        let Ok(g) = self.write_phase_metric.read() else {
            return;
        };
        if let Some(h) = g.as_ref() {
            h.with_label_values(&[phase]).observe(dur.as_secs_f64());
        }
    }

    /// Toggle group-commit mode. When `enabled` is false, every
    /// `write_chunk` calls `device.sync()` before returning (the
    /// pre-2026-05-04 behavior). When true, per-write fsync is
    /// deferred — callers must invoke [`flush`] periodically (the
    /// runtime spawns a 100 ms tick) to keep the on-disk state
    /// fresh. See the field doc on `sync_per_write` for the crash
    /// safety story.
    ///
    /// [`flush`]: Self::flush
    pub fn set_sync_per_write(&self, enabled: bool) {
        self.sync_per_write
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
        // Mirror the knob into the fjall meta store so its
        // `WriteBatch::commit` durability matches the device-side
        // behavior. Without this, a `sync_per_write=false` runtime
        // would still pay an inline fjall fsync per chunk meta
        // mutation — the same trap the device path already escaped.
        self.meta.set_sync_per_write(enabled);
    }

    /// [`ChunkFlusher::flush`].
    ///
    /// # Errors
    /// Returns `ChunkError` if the device or the record store cannot sync.
    pub fn flush(&self) -> Result<(), ChunkError> {
        self.flusher().flush()
    }

    /// For whoever makes the store durable: the server's periodic task, and
    /// its hook for a client's `fsync(2)`. Neither waits for a writer.
    #[must_use]
    pub fn flusher(&self) -> ChunkFlusher {
        ChunkFlusher {
            // Also if it has one device only: the pool counts the syncs that fail.
            device: std::sync::Arc::clone(&self.pool) as _,
            meta: self.meta.flusher(),
            released: std::sync::Arc::clone(&self.released),
            shared: std::sync::Arc::clone(&self.shared_flush),
        }
    }

    /// Held from the look at a record until its change is stored and in
    /// memory. Two changes at once could be stored in the other order: the
    /// next start would then go by a count that is too low, or by space that
    /// is free.
    fn one_at_a_time(&self, chunk_id: &ChunkId) -> std::sync::MutexGuard<'_, ()> {
        let which = usize::from(chunk_id.0[0]) % CHANGING;
        self.changing[which]
            .lock()
            .lock_or_die("persistent_store.changing")
    }

    /// Changes a chunk's record, on the disk and then in memory. `None` if
    /// there is no such chunk.
    fn change_record(
        &self,
        chunk_id: &ChunkId,
        change: impl FnOnce(&mut ChunkRecord) -> Result<(), ChunkError>,
    ) -> Result<Option<u64>, ChunkError> {
        let _changing = self.one_at_a_time(chunk_id);
        self.change_record_held(chunk_id, change)
    }

    /// See [`ChunkEntry::is_without_bytes`].
    fn is_without_bytes(&self, chunk_id: &ChunkId) -> bool {
        let chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
        chunks
            .get(chunk_id)
            .is_some_and(ChunkEntry::is_without_bytes)
    }

    /// [`Self::change_record`] for a caller that has [`Self::one_at_a_time`].
    fn change_record_held(
        &self,
        chunk_id: &ChunkId,
        change: impl FnOnce(&mut ChunkRecord) -> Result<(), ChunkError>,
    ) -> Result<Option<u64>, ChunkError> {
        let mut record = {
            let chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
            let Some(entry) = chunks.get(chunk_id) else {
                return Ok(None);
            };
            entry.record.clone()
        };
        change(&mut record)?;
        self.meta.put_chunk(&record)?;
        let count = record.refcount;
        let mut chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
        if let Some(entry) = chunks.get_mut(chunk_id) {
            entry.record = record;
        }
        Ok(Some(count))
    }

    /// Space that no record names any more. If records are not synced one by
    /// one, it is free after the next [`ChunkFlusher::flush`].
    fn release(&self, extents: &[Extent]) {
        if self
            .sync_per_write
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            free_all(&*self.device, extents);
        } else {
            let mut released = self.released.lock().lock_or_die("chunk.released");
            released.extend_from_slice(extents);
        }
    }

    /// The sets of fragment `index` that are recorded on a device that is gone.
    fn away_sets(&self, chunk_id: &ChunkId, index: u32) -> Vec<(u32, FragmentSet)> {
        let away = self.away.lock().lock_or_die("persistent_store.away");
        let there = away.get(chunk_id).into_iter().flat_map(|a| &a.fragments);
        let there = there.filter(|f| f.fragment_index == index);
        there.map(part_of).collect()
    }

    /// The records of these fragments were replaced or removed.
    fn forget_away(&self, chunk_id: &ChunkId, gone: &[(u32, FragmentSet)]) {
        let mut extents = Vec::new();
        let mut away = self.away.lock().lock_or_die("persistent_store.away");
        if let Some(of_chunk) = away.get_mut(chunk_id) {
            of_chunk.fragments.retain(|f| {
                let stays = !gone.contains(&part_of(f));
                extents.extend((!stays).then(|| f.extent()));
                stays
            });
        }
        drop(away);
        // The device may be there, and only not give the bytes.
        extents.retain(|e| self.pool.has(e));
        self.release(&extents);
    }

    /// The references and the retention holds of a chunk that is stored again because a
    /// device is gone. They are the new copy's too.
    fn kept_of_away(&self, chunk_id: &ChunkId) -> (u64, Vec<String>) {
        let away = self.away.lock().lock_or_die("persistent_store.away");
        let chunk = away.get(chunk_id).and_then(|a| a.chunk.as_ref());
        chunk.map_or_else(Default::default, |c| {
            (c.record.refcount, c.record.retention_holds.clone())
        })
    }

    /// The holds of a chunk change, also if it is not served because a device is gone.
    fn change_holds(
        &self,
        chunk_id: &ChunkId,
        change: impl Fn(&mut Vec<String>),
    ) -> Result<(), ChunkError> {
        let _changing = self.one_at_a_time(chunk_id);
        let served = self.change_record_held(chunk_id, |record| {
            change(&mut record.retention_holds);
            Ok(())
        })?;
        if served.is_some() {
            return Ok(());
        }
        let changed = self.change_away_held(chunk_id, |record| {
            change(&mut record.retention_holds);
            Ok(())
        })?;
        changed.map(drop).ok_or(ChunkError::NotFound(*chunk_id))
    }

    /// [`Self::change_record_held`] of a chunk that is not served because a device is gone.
    fn change_away_held(
        &self,
        chunk_id: &ChunkId,
        change: impl FnOnce(&mut ChunkRecord) -> Result<(), ChunkError>,
    ) -> Result<Option<u64>, ChunkError> {
        let record = {
            let away = self.away.lock().lock_or_die("persistent_store.away");
            let chunk = away.get(chunk_id).and_then(|a| a.chunk.as_ref());
            chunk.map(|c| c.record.clone())
        };
        let Some(mut record) = record else {
            return Ok(None);
        };
        change(&mut record)?;
        self.meta.put_chunk(&record)?;
        let count = record.refcount;
        let mut away = self.away.lock().lock_or_die("persistent_store.away");
        if let Some(chunk) = away.get_mut(chunk_id).and_then(|a| a.chunk.as_mut()) {
            chunk.record = record;
        }
        Ok(Some(count))
    }

    /// Another record replaced that of the chunk: what was left of the old one
    /// is not needed any more.
    fn replaced_away_chunk(&self, chunk_id: &ChunkId) {
        let old = {
            let mut away = self.away.lock().lock_or_die("persistent_store.away");
            away.get_mut(chunk_id).and_then(|a| a.chunk.take())
        };
        if let Some(old) = old {
            self.release(&old.extents);
        }
    }

    /// Whether a device that this store had was gone when it was opened. What
    /// was on it has to be stored again from other nodes (I-D1).
    #[must_use]
    pub fn lacks_a_device(&self) -> bool {
        self.lacks_a_device
    }

    /// Borrow the device backend handle. Returns a cheap `Arc`
    /// clone that callers (typically the runtime's periodic flush
    /// task) hold to call `sync()` directly without going through
    /// the [`SyncBridge`] mutex — flushing the device is `&self`
    /// and doesn't need exclusive access to the chunk store.
    ///
    /// [`SyncBridge`]: crate::async_ops::SyncBridge
    #[must_use]
    pub fn device_handle(&self) -> std::sync::Arc<dyn DeviceBackend> {
        std::sync::Arc::clone(&self.device)
    }

    /// Add an affinity pool. Best-effort persists `pools.json` —
    /// admin-rate frequency, drops the persist on I/O error and
    /// logs (the pool is still in the in-memory cache and a
    /// subsequent admin write will rewrite the JSON).
    pub fn add_pool(&self, pool: AffinityPool) {
        self.pools.insert(pool.name.clone(), pool);
        self.refresh_pools_snapshot();
        if let Err(e) = save_pools(&self.pools_path, &self.pools) {
            tracing::warn!(error = %e, "persist pools.json failed");
        }
    }

    // ADR-022 rev-4 (2026-05-06): the old `save_meta` /
    // `save_frag_meta` JSON-rewrite-the-world helpers are gone.
    // Each mutating op now writes ONE record through
    // [`FjallMetaStore`] — O(1) per op vs the previous O(N)
    // in-store-size cost. The save_meta/save_frag_meta phase labels
    // on the `kiseki_chunk_persistent_write_phase_duration_seconds`
    // histogram are retained for dashboard continuity (they now
    // measure the fjall record-put round-trip).

    /// Reconstruct an Envelope from persisted metadata + device data.
    ///
    /// Reads each extent in order and concatenates the ciphertext.
    /// Single-extent chunks (the common case) read one extent; chunks
    /// that exceeded the per-extent cap at write time read all of them.
    fn reconstruct_envelope(
        &self,
        record: &ChunkRecord,
        extents: &[Extent],
    ) -> Result<Envelope, ChunkError> {
        let mut ciphertext: Vec<u8> =
            Vec::with_capacity(usize::try_from(record.data_bytes).unwrap_or(0));
        for extent in extents {
            let part = self
                .device
                .read(extent)
                .map_err(|e| ChunkError::Io(e.to_string()))?;
            ciphertext.extend_from_slice(&part);
        }
        // An erasure-coded chunk has a record here and its data elsewhere.
        if !extents.is_empty() {
            as_long_as_recorded(&ciphertext, record.data_bytes)?;
        }

        Ok(Envelope {
            ciphertext,
            auth_tag: record.auth_tag,
            nonce: record.nonce,
            system_epoch: kiseki_common::tenancy::KeyEpoch(record.system_epoch),
            tenant_epoch: record.tenant_epoch.map(kiseki_common::tenancy::KeyEpoch),
            tenant_wrapped_material: record.tenant_wrapped_material.clone(),
            chunk_id: ChunkId(record.chunk_id),
        })
    }

    /// The bytes of this fragment are written. The record takes the place of the
    /// one of the same set.
    fn record_fragment(&self, record: FragmentRecord) -> Result<(), ChunkError> {
        let (chunk_id, index) = (ChunkId(record.chunk_id), record.fragment_index);
        let (set, pool) = (record.auth_tag, record.pool_name.clone());
        let _changing = self.one_at_a_time(&chunk_id);
        self.meta.put_fragment(&record)?;
        let old = {
            let mut fragments = self
                .fragments
                .lock()
                .lock_or_die("persistent_store.fragments");
            let sets = fragments.entry((chunk_id, index)).or_default();
            let old = sets.iter().position(|f| f.auth_tag == set);
            let old = old.map(|at| sets.swap_remove(at));
            sets.push(record);
            old
        };
        self.count_segment(chunk_id, Some(index), &pool);
        // Space is given back once the new record is stored.
        if let Some(old) = old {
            self.release(&[old.extent()]);
        }
        self.forget_away(&chunk_id, &[(index, set)]);
        Ok(())
    }

    /// It is stored now under the name `pool`.
    fn count_segment(&self, id: ChunkId, index: Option<u32>, pool: &str) {
        if is_segment(pool) {
            let segments = self.segments.lock();
            let mut segments = segments.lock_or_die("persistent_store.segments");
            segments.insert((id, index));
        }
    }

    /// Where a whole copy or a fragment is, if it is of a segment.
    fn segment_extents(&self, (id, index): &SegmentPart) -> Vec<Extent> {
        if let Some(index) = index {
            let pieces = self.fragments_of(id, *index).into_iter();
            let pieces = pieces.filter(|f| is_segment(&f.pool_name));
            return pieces.map(|f| f.extent()).collect();
        }
        let chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
        let chunk = chunks.get(id);
        let chunk = chunk.filter(|c| is_segment(&c.record.pool_name));
        chunk.map(|c| c.extents.clone()).unwrap_or_default()
    }

    /// It was not there. If it is stored again at this moment, it is counted again after this.
    fn forget_segment(&self, part: &SegmentPart) {
        let segments = self.segments.lock();
        let mut segments = segments.lock_or_die("persistent_store.segments");
        if self.segment_extents(part).is_empty() {
            segments.remove(part);
        }
    }

    /// Where the chunks of a pool go first.
    fn tier_of(&self, pool: &str) -> Option<StorageTier> {
        if is_segment(pool) {
            roomiest(&self.device.device_breakdown())
        } else {
            crate::store::tier_for_pool(pool)
        }
    }

    /// Space on the device. If it is full, what was released is free after a
    /// flush, and that is not left to the next one.
    fn alloc(
        &self,
        size: u64,
        tier: Option<kiseki_block::StorageTier>,
    ) -> Result<Extent, ChunkError> {
        let got = match self.device.alloc_in_tier(size, tier) {
            Err(kiseki_block::AllocError::DeviceFull { .. }) if self.flush().is_ok() => {
                self.device.alloc_in_tier(size, tier)
            }
            got => got,
        };
        got.map_err(|e| ChunkError::Io(e.to_string()))
    }

    /// Allocate + write a payload across one or more extents.
    ///
    /// Returns the list of extents holding the payload, in order. On
    /// any failure, all extents allocated by this call are freed
    /// best-effort so the device doesn't leak space.
    fn alloc_and_write_chunked(
        &self,
        data: &[u8],
        tier: Option<kiseki_block::StorageTier>,
    ) -> Result<Vec<Extent>, ChunkError> {
        #[allow(clippy::cast_possible_truncation)]
        let max_payload = MAX_EXTENT_PAYLOAD_BYTES as usize;
        let mut extents: Vec<Extent> = Vec::new();
        let mut written = 0;
        while written < data.len() {
            let take = (data.len() - written).min(max_payload);
            let extent = match self.alloc(take as u64, tier) {
                Ok(e) => e,
                Err(e) => {
                    for ext in &extents {
                        let _ = self.device.free(ext);
                    }
                    return Err(e);
                }
            };
            if let Err(e) = self.device.write(&extent, &data[written..written + take]) {
                let _ = self.device.free(&extent);
                for ext in &extents {
                    let _ = self.device.free(ext);
                }
                return Err(ChunkError::Io(e.to_string()));
            }
            extents.push(extent);
            written += take;
        }
        Ok(extents)
    }

    /// The records of fragment `index`, one for each set.
    fn fragments_of(&self, chunk_id: &ChunkId, index: u32) -> Vec<FragmentRecord> {
        let fragments = self
            .fragments
            .lock()
            .lock_or_die("persistent_store.fragments");
        let sets = fragments.get(&(*chunk_id, index));
        sets.cloned().unwrap_or_default()
    }
}

/// What is on the device has a checksum of its own, so another write's bytes
/// pass that. Most of them have another length.
fn as_long_as_recorded(bytes: &[u8], recorded: u64) -> Result<(), ChunkError> {
    if bytes.len() as u64 == recorded {
        return Ok(());
    }
    Err(ChunkError::Io(format!(
        "{} bytes on the device, the record says {recorded}",
        bytes.len()
    )))
}

fn is_segment(pool: &str) -> bool {
    pool == AUDIT_SEGMENTS
}

/// The tier with the most bytes in all, used or not: so it stays the same one.
fn roomiest(devices: &[DeviceUsage]) -> Option<StorageTier> {
    let takes_data = devices.iter().filter(|d| d.takes_data);
    let tiers = takes_data.map(|d| StorageTier::of(d.medium));
    let size = |tier: &StorageTier| -> u64 {
        let of = devices
            .iter()
            .filter(|d| StorageTier::of(d.medium) == *tier);
        of.map(|d| d.total_bytes).sum()
    };
    tiers.max_by_key(size)
}

/// One reference more.
fn one_more(record: &mut ChunkRecord) -> Result<(), ChunkError> {
    let more = record.refcount.checked_add(1);
    record.refcount = more.ok_or_else(|| ChunkError::Io("refcount overflow".into()))?;
    Ok(())
}

impl ChunkOps for PersistentChunkStore {
    fn write_chunk(&self, envelope: Envelope, pool: &str) -> Result<bool, ChunkError> {
        let chunk_id = envelope.chunk_id;

        // GH #137: the chunks index lock is released across the device
        // I/O so concurrent writers parallelize. Correctness against
        // the dedup race is preserved by a re-check after I/O (see the
        // "lost-race" branch below); who loses the race frees what it wrote.
        let dedup_started = std::time::Instant::now();
        // Dedup fast path: the chunk is here, so it has one reference more.
        if !self.is_without_bytes(&chunk_id) && self.change_record(&chunk_id, one_more)?.is_some() {
            self.observe_write_phase("save_meta", dedup_started.elapsed());
            return Ok(false);
        }
        self.observe_write_phase("dedup_check", dedup_started.elapsed());

        // Allocate + write ciphertext WITHOUT the chunks lock held,
        // splitting across multiple extents if it exceeds the
        // per-extent cap (Bug 5 fix). After a crash between writes and
        // metadata persist the extents stay in use (ADR-029 F-I6; nothing
        // reclaims them today).
        //
        // Empty payloads (POSIX `touch` / NFSv4 OPEN-CREATE on a
        // zero-byte file) skip device allocation entirely. The
        // metadata stores `extents = []`, `extent_offset = 0`,
        // `extent_length = 0` — `reconstruct_envelope` returns the
        // empty ciphertext from the empty extents Vec without
        // touching the device.
        let data = &envelope.ciphertext;
        let data_bytes = data.len() as u64;
        let tier = self.tier_of(pool);
        let extent_io_started = std::time::Instant::now();
        let extents: Vec<Extent> = if data.is_empty() {
            Vec::new()
        } else {
            self.alloc_and_write_chunked(data, tier)?
        };
        self.observe_write_phase("extent_io", extent_io_started.elapsed());
        let stored_bytes: u64 = extents.iter().map(|e| e.length).sum();

        // Build the persistent record. The first extent goes into
        // the legacy `extent_offset/extent_length` pair; any
        // additional extents go into `extra_extents`. Empty chunks
        // keep the legacy fields at (0, 0).
        let (first_offset, first_length) = extents.first().map_or((0, 0), |e| (e.offset, e.length));
        let extra_extents: Vec<(u64, u64)> = extents
            .iter()
            .skip(1)
            .map(|e| (e.offset, e.length))
            .collect();
        let mut record = ChunkRecord {
            chunk_id: chunk_id.0,
            refcount: 1,
            retention_holds: Vec::new(),
            pool_name: pool.to_owned(),
            stored_bytes,
            data_bytes,
            extent_offset: first_offset,
            extent_length: first_length,
            extra_extents,
            nonce: envelope.nonce,
            auth_tag: envelope.auth_tag,
            system_epoch: envelope.system_epoch.0,
            tenant_epoch: envelope.tenant_epoch.map(|e| e.0),
            tenant_wrapped_material: envelope.tenant_wrapped_material.clone(),
        };

        // Look again: another writer may have stored this chunk during our I/O.
        let changing = self.one_at_a_time(&chunk_id);
        let save_started = std::time::Instant::now();
        // What the writer of an EC chunk has here is a record without the
        // bytes. This write brings them, and the record goes on with them.
        let bare = self.is_without_bytes(&chunk_id);
        let known = {
            let chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
            let known = chunks.get(&chunk_id).filter(|_| bare);
            known.map(|e| (e.record.refcount, e.record.retention_holds.clone()))
        };
        let lost = known.is_none() && self.change_record_held(&chunk_id, one_more)?.is_some();
        if lost {
            // No record ever named what we wrote.
            free_all(&*self.device, &extents);
        } else {
            let (references, holds) = self.kept_of_away(&chunk_id);
            record.refcount = references;
            record.retention_holds = holds;
            one_more(&mut record)?;
            if let Some((references, holds)) = known {
                record.refcount = references;
                record.retention_holds.extend(holds);
                one_more(&mut record)?;
            }
            self.meta.put_chunk(&record)?;
            self.replaced_away_chunk(&chunk_id);
            // DashMap shard lock — a writer for pool A doesn't
            // contend with a writer for pool B.
            if let Some(mut p) = self.pools.get_mut(pool) {
                p.used_bytes += data_bytes;
            }
            {
                let mut chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
                chunks.insert(chunk_id, ChunkEntry { record, extents });
            }
            self.count_segment(chunk_id, None, pool);
        }
        drop(changing);
        self.observe_write_phase("save_meta", save_started.elapsed());
        if lost {
            return Ok(false);
        }
        if self
            .sync_per_write
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            let sync_started = std::time::Instant::now();
            self.device
                .sync()
                .map_err(|e| ChunkError::Io(e.to_string()))?;
            self.observe_write_phase("device_sync", sync_started.elapsed());
        }

        Ok(true)
    }

    /// GH #137: atomic dedup pre-flight in ONE chunk-index critical
    /// section (no device I/O), so the gateway's per-write
    /// `try_increment_if_exists` runs under `SyncBridge`'s read lock and
    /// no longer serializes writers. Overrides the two-step trait default
    /// (which is only atomic under `&mut self` exclusivity).
    fn try_increment_if_exists(&self, chunk_id: &ChunkId) -> Result<Option<u64>, ChunkError> {
        self.change_record(chunk_id, one_more)
    }

    fn read_chunk(&self, chunk_id: &ChunkId) -> Result<Envelope, ChunkError> {
        let chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
        let entry = chunks.get(chunk_id).filter(|e| !e.is_without_bytes());
        let entry = entry.ok_or(ChunkError::NotFound(*chunk_id))?;
        self.reconstruct_envelope(&entry.record, &entry.extents)
    }

    /// Register a `chunk_id` in the dedup `chunks` map without doing any
    /// device I/O — used by `ClusteredChunkStore::write_chunk`'s EC
    /// branch after `write_chunk_ec` has successfully placed all
    /// fragments. Without this hook, EC-mode writes only populate the
    /// `fragments` map, leaving `chunks` empty; the gateway's pre-write
    /// `try_increment_if_exists` then always misses and EC clusters
    /// silently re-encrypt + re-fan duplicate content. The inserted
    /// record carries zero-extent fields (the data lives in fragments,
    /// not extents) — `ClusteredChunkStore::read_chunk` always uses the
    /// EC ladder on EC strategies, so no caller reads via the local
    /// extents from this entry.
    ///
    /// `data_bytes` is read from `envelope.ciphertext.len()`. The
    /// caller may pass an envelope with the ciphertext drained to an
    /// empty `Vec` to save a clone — in that case it MUST pre-resize the
    /// `Vec` to `original_len` (the value `read_chunk_ec`'s `original_len`
    /// argument expects); the bytes themselves are never read here.
    ///
    /// On a second call for the same `chunk_id` (same-content dedup)
    /// this just bumps refcount, mirroring [`Self::write_chunk`]'s
    /// dedup-hit branch.
    ///
    /// # Errors
    /// Returns the same `ChunkError` shapes [`Self::write_chunk`] uses
    /// for refcount overflow or meta-store persistence failure.
    fn register_ec_chunk(&self, envelope: &Envelope, pool: &str) -> Result<bool, ChunkError> {
        let chunk_id = envelope.chunk_id;
        let data_bytes = envelope.ciphertext.len() as u64;

        let _changing = self.one_at_a_time(&chunk_id);
        if self.change_record_held(&chunk_id, one_more)?.is_some() {
            return Ok(false);
        }
        let (references, retention_holds) = self.kept_of_away(&chunk_id);
        let mut record = ChunkRecord {
            chunk_id: chunk_id.0,
            refcount: references,
            retention_holds,
            pool_name: pool.to_owned(),
            // EC fragments aren't extents on THIS node — the
            // stored bytes count is across the cluster, so
            // we don't double-count local bytes here. data
            // bytes is the pre-EC ciphertext length used for
            // trimming on decode.
            stored_bytes: 0,
            data_bytes,
            extent_offset: 0,
            extent_length: 0,
            extra_extents: Vec::new(),
            nonce: envelope.nonce,
            auth_tag: envelope.auth_tag,
            system_epoch: envelope.system_epoch.0,
            tenant_epoch: envelope.tenant_epoch.map(|e| e.0),
            tenant_wrapped_material: envelope.tenant_wrapped_material.clone(),
        };
        one_more(&mut record)?;
        self.meta.put_chunk(&record)?;
        self.replaced_away_chunk(&chunk_id);
        let extents = Vec::new();
        let mut chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
        chunks.insert(chunk_id, ChunkEntry { record, extents });
        Ok(true)
    }

    fn segments(&self) -> Vec<SegmentPart> {
        let segments = self.segments.lock();
        let segments = segments.lock_or_die("persistent_store.segments");
        segments.iter().copied().collect()
    }

    fn on_devices(&self, parts: &[SegmentPart]) -> Vec<OnDevice> {
        let mut extents = Vec::new();
        for part in parts {
            let of = self.segment_extents(part);
            if of.is_empty() {
                self.forget_segment(part);
            }
            extents.extend(of);
        }
        let devices = self.device.device_breakdown().into_iter();
        let taken = self.device.taken_by(&extents);
        let tier = self.tier_of(AUDIT_SEGMENTS);
        let both = devices.zip(taken).map(|(device, taken)| OnDevice {
            device_id: device.device_id,
            taken,
            total: device.total_bytes,
            goes_here: tier == Some(StorageTier::of(device.medium)),
        });
        both.collect()
    }

    fn storage_stats(&self) -> crate::store::StorageStats {
        // Device capacity is authoritative for used/total (a DevicePool
        // sums every JBOD member). Dedup accounting iterates the
        // in-memory chunk map (the same map already held fully in RAM),
        // so it can't drift from a missed mutation site. Called at a low
        // cadence (metric refresh + admin query), not on the hot path.
        let (device_used_bytes, device_total_bytes) = self.device.capacity();
        let chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
        let mut logical_bytes = 0u64;
        let mut physical_bytes = 0u64;
        for entry in chunks.values() {
            physical_bytes = physical_bytes.saturating_add(entry.record.data_bytes);
            logical_bytes = logical_bytes.saturating_add(
                entry
                    .record
                    .data_bytes
                    .saturating_mul(entry.record.refcount),
            );
        }
        crate::store::StorageStats {
            device_used_bytes,
            device_total_bytes,
            logical_bytes,
            physical_bytes,
            chunk_count: u64::try_from(chunks.len()).unwrap_or(u64::MAX),
        }
    }

    fn increment_refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError> {
        self.change_record(chunk_id, one_more)?
            .ok_or(ChunkError::NotFound(*chunk_id))
    }

    fn decrement_refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError> {
        let one_less = |record: &mut ChunkRecord| {
            let less = record.refcount.checked_sub(1);
            record.refcount = less.ok_or(ChunkError::RefcountUnderflow(*chunk_id))?;
            Ok(())
        };
        let _changing = self.one_at_a_time(chunk_id);
        let count = match self.change_record_held(chunk_id, one_less)? {
            None => self.change_away_held(chunk_id, one_less)?,
            served => served,
        };
        count.ok_or(ChunkError::NotFound(*chunk_id))
    }

    fn set_retention_hold(
        &mut self,
        chunk_id: &ChunkId,
        hold_name: &str,
    ) -> Result<(), ChunkError> {
        self.change_holds(chunk_id, |holds| {
            if !holds.iter().any(|h| h == hold_name) {
                holds.push(hold_name.to_owned());
            }
        })
    }

    fn release_retention_hold(
        &mut self,
        chunk_id: &ChunkId,
        hold_name: &str,
    ) -> Result<(), ChunkError> {
        self.change_holds(chunk_id, |holds| holds.retain(|h| h != hold_name))
    }

    fn gc_fenced(&mut self, fenced: &dyn Fn(&mut dyn FnMut()) -> bool) -> u64 {
        let mut chunks = self.chunks.lock().unwrap_or_else(|e| {
            tracing::warn!("mutex poisoned in gc, recovering");
            e.into_inner()
        });

        let to_remove: Vec<(ChunkId, Vec<Extent>, String, Option<u64>)> = chunks
            .iter()
            .filter(|(_, e)| can_gc(&e.record))
            .map(|(id, e)| {
                (
                    *id,
                    e.extents.clone(),
                    e.record.pool_name.clone(),
                    // Nothing was added for a record without bytes.
                    (!e.is_without_bytes()).then_some(e.record.data_bytes),
                )
            })
            .collect();

        let mut freed_count: u64 = 0;

        for (id, extents, pool_name, data_bytes) in &to_remove {
            // I-C2b: each chunk's free runs inside the reclaim fence; the
            // sweep stops at the first refusal.
            let ran = fenced(&mut || {
                // The record first: as long as it is there, nobody else may
                // write where it points. If it stays, the next gc tries again.
                if let Err(e) = self.meta.remove_chunk(id) {
                    tracing::warn!(chunk_id = %id, error = %e, "gc: record not removed, skipping");
                    return;
                }
                chunks.remove(id);
                self.release(extents);
                freed_count += 1;
                if let Some(mut p) = self.pools.get_mut(pool_name.as_str()) {
                    p.used_bytes = p.used_bytes.saturating_sub(data_bytes.unwrap_or(0));
                }
            });
            if !ran {
                break;
            }
        }

        drop(chunks);
        let unused: Vec<ChunkId> = {
            let away = self.away.lock().lock_or_die("persistent_store.away");
            let unused = |a: &Away| {
                let record = a.chunk.as_ref().map(|c| &c.record);
                record.is_some_and(can_gc)
            };
            let all = away.iter().filter(|(_, a)| unused(a));
            all.map(|(id, _)| *id).collect()
        };
        for id in &unused {
            let ran = fenced(&mut || {
                if let Err(e) = self.meta.remove_chunk(id) {
                    tracing::warn!(chunk_id = %id, error = %e, "gc: record not removed, skipping");
                    return;
                }
                self.replaced_away_chunk(id);
                freed_count += 1;
            });
            if !ran {
                break;
            }
        }
        if freed_count == 0 {
            return 0;
        }
        if let Err(e) = self.flush() {
            tracing::warn!(error = %e, "gc: not synced, the space is free after the next flush");
        }

        freed_count
    }

    fn refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError> {
        let chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
        chunks
            .get(chunk_id)
            .map(|e| e.record.refcount)
            .ok_or(ChunkError::NotFound(*chunk_id))
    }

    /// Every chunk of which this node has something: a copy, a fragment, or
    /// the record of an EC chunk that was written here. Used by the search
    /// for orphaned chunks (F-D7).
    fn list_chunk_ids(&self) -> Vec<ChunkId> {
        let mut ids: HashSet<ChunkId> = {
            let chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
            chunks.keys().copied().collect()
        };
        let fragments = self
            .fragments
            .lock()
            .lock_or_die("persistent_store.fragments");
        ids.extend(fragments.keys().map(|(id, _)| *id));
        ids.into_iter().collect()
    }

    fn write_fragment(&self, index: u32, fragment: Envelope, pool: &str) -> Result<(), ChunkError> {
        let chunk_id = fragment.chunk_id;
        let data_bytes = fragment.ciphertext.len() as u64;
        let extent = self.alloc(data_bytes, self.tier_of(pool))?;
        if let Err(e) = self.device.write(&extent, &fragment.ciphertext) {
            free_all(&*self.device, &[extent]);
            return Err(ChunkError::Io(e.to_string()));
        }
        let record = FragmentRecord {
            chunk_id: chunk_id.0,
            fragment_index: index,
            extent_offset: extent.offset,
            extent_length: extent.length,
            data_bytes,
            nonce: fragment.nonce,
            auth_tag: fragment.auth_tag,
            system_epoch: fragment.system_epoch.0,
            tenant_epoch: fragment.tenant_epoch.map(|e| e.0),
            tenant_wrapped_material: fragment.tenant_wrapped_material,
            pool_name: pool.to_owned(),
            durable: false,
        };

        self.record_fragment(record)
    }

    fn keep_durably(
        store: &parking_lot::RwLock<Self>,
        index: u32,
        part: Envelope,
        pool: &str,
        digest: [u8; 32],
        kept: &dyn Fn(),
    ) -> Result<(), ChunkError> {
        if index == WHOLE_COPY {
            keep::whole(store, part, digest, kept)
        } else {
            keep::fragment(store, index, part, pool, digest, kept)
        }
    }

    fn drop_older(
        &mut self,
        chunk_id: &ChunkId,
        index: u32,
        kept: FragmentSet,
        up_to: u64,
    ) -> Result<bool, ChunkError> {
        self.drop_sets_up_to(chunk_id, index, kept, up_to)
    }

    fn read_fragment(
        &self,
        chunk_id: &ChunkId,
        index: u32,
        set: Option<FragmentSet>,
    ) -> Result<Envelope, ChunkError> {
        let sets = self.fragments_of(chunk_id, index).into_iter();
        let fragment = sets
            .filter(|f| set.is_none_or(|set| f.auth_tag == set))
            .max_by_key(|f| (f.system_epoch, f.auth_tag))
            .ok_or(ChunkError::NotFound(*chunk_id))?;
        let ciphertext = self.device.read(&fragment.extent());
        let ciphertext = ciphertext.map_err(|e| ChunkError::Io(e.to_string()))?;
        as_long_as_recorded(&ciphertext, fragment.data_bytes)?;
        Ok(Envelope {
            ciphertext,
            auth_tag: fragment.auth_tag,
            nonce: fragment.nonce,
            system_epoch: kiseki_common::tenancy::KeyEpoch(fragment.system_epoch),
            tenant_epoch: fragment.tenant_epoch.map(kiseki_common::tenancy::KeyEpoch),
            tenant_wrapped_material: fragment.tenant_wrapped_material,
            chunk_id: *chunk_id,
        })
    }

    fn sealed_under(&self, up_to: u64) -> Result<SealedUnder, ChunkError> {
        let mut found = SealedUnder::default();
        let chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
        // One that nobody refers to any more is there until it is freed.
        for (id, copy) in chunks.iter().filter(|(_, e)| !e.is_without_bytes()) {
            found.count(*id, copy.record.system_epoch, up_to);
        }
        drop(chunks);
        let fragments = self
            .fragments
            .lock()
            .lock_or_die("persistent_store.fragments");
        for ((id, _), parts) in fragments.iter() {
            for part in parts {
                found.count(*id, part.system_epoch, up_to);
            }
        }
        drop(fragments);
        let away = self.away.lock().lock_or_die("persistent_store.away");
        for (id, of_chunk) in away.iter() {
            // Each had bytes, or no device of it would be missing.
            let epochs = of_chunk.chunk.iter().map(|e| e.record.system_epoch);
            for epoch in epochs.chain(of_chunk.fragments.iter().map(|f| f.system_epoch)) {
                found.count(*id, epoch, up_to);
            }
        }
        Ok(found)
    }

    fn fragment_sets(&self, chunk_id: &ChunkId, index: u32) -> Vec<StoredSet> {
        if index == WHOLE_COPY {
            let chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
            // An empty file is a whole copy of nothing.
            let copy = chunks.get(chunk_id);
            let copy = copy.filter(|e| e.record.refcount > 0 && !e.is_without_bytes());
            let copy = copy.map(|e| StoredSet {
                epoch: e.record.system_epoch,
                set: e.record.auth_tag,
            });
            return copy.into_iter().collect();
        }
        let fragments = self
            .fragments
            .lock()
            .lock_or_die("persistent_store.fragments");
        let sets = fragments.get(&(*chunk_id, index)).into_iter().flatten();
        sets.map(|f| StoredSet {
            epoch: f.system_epoch,
            set: f.auth_tag,
        })
        .collect()
    }

    fn delete_fragment(
        &mut self,
        chunk_id: &ChunkId,
        fragment_index: u32,
    ) -> Result<bool, ChunkError> {
        let mut gone = self.away_sets(chunk_id, fragment_index);
        let here = self.fragments_of(chunk_id, fragment_index);
        gone.extend(here.iter().map(|f| (fragment_index, f.auth_tag)));
        if gone.is_empty() {
            return Ok(false);
        }
        self.meta.remove_fragments(chunk_id, &gone)?;
        self.forget_away(chunk_id, &gone);
        let mut fragments = self
            .fragments
            .lock()
            .lock_or_die("persistent_store.fragments");
        fragments.remove(&(*chunk_id, fragment_index));
        drop(fragments);
        self.release(&here.iter().map(FragmentRecord::extent).collect::<Vec<_>>());
        Ok(true)
    }

    fn delete_chunk_force(&mut self, chunk_id: &ChunkId) -> Result<bool, ChunkError> {
        // Looked up one by one: a walk over all fragments of the node
        // would hold the lock too long for each chunk freed.
        let here: Vec<FragmentRecord> = (0..=MAX_FRAGMENT_INDEX)
            .flat_map(|i| self.fragments_of(chunk_id, i))
            .collect();
        let set = |f: &FragmentRecord| (f.fragment_index, f.auth_tag);
        let mut records: Vec<(u32, FragmentSet)> = here.iter().map(set).collect();
        // Also what is recorded on a device that is gone: it must not come
        // back with the device, and what is left of it here is in use.
        let away = {
            let away = self.away.lock().lock_or_die("persistent_store.away");
            let of_chunk = away.get(chunk_id);
            let of_chunk = of_chunk.filter(|a| a.chunk.is_some() || !a.fragments.is_empty());
            of_chunk.map(|a| a.fragments.iter().map(part_of).collect::<Vec<_>>())
        };
        if records.is_empty() && away.is_none() && self.refcount(chunk_id).is_err() {
            return Ok(false);
        }
        let away = away.unwrap_or_default();
        records.extend(&away);
        // The records first, all in one batch: as long as one is there, nobody
        // else may write where it points.
        self.meta.remove_chunk_and_fragments(chunk_id, &records)?;
        self.replaced_away_chunk(chunk_id);
        self.forget_away(chunk_id, &away);
        let mut away = self.away.lock().lock_or_die("persistent_store.away");
        away.remove(chunk_id);
        drop(away);
        let chunk = {
            let mut chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
            chunks.remove(chunk_id)
        };
        if let Some(entry) = chunk {
            self.release(&entry.extents);
            // Nothing was added for a record without bytes.
            let pool = self.pools.get_mut(entry.record.pool_name.as_str());
            if let Some(mut p) = pool.filter(|_| !entry.is_without_bytes()) {
                p.used_bytes = p.used_bytes.saturating_sub(entry.record.data_bytes);
            }
        }
        let mut fragments = self
            .fragments
            .lock()
            .lock_or_die("persistent_store.fragments");
        for f in &here {
            fragments.remove(&(*chunk_id, f.fragment_index));
        }
        drop(fragments);
        self.release(&here.iter().map(FragmentRecord::extent).collect::<Vec<_>>());
        Ok(true)
    }

    fn reclaim(&mut self, chunk_id: &ChunkId) -> Result<bool, ChunkError> {
        let held = {
            let chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
            let entry = chunks.get(chunk_id);
            entry.is_some_and(|e| !e.record.retention_holds.is_empty())
        };
        if held || !self.kept_of_away(chunk_id).1.is_empty() {
            return Err(ChunkError::RetentionHoldActive(*chunk_id));
        }
        self.delete_chunk_force(chunk_id)
    }

    fn list_fragments(&self, chunk_id: &ChunkId) -> Vec<u32> {
        let target = *chunk_id;
        let fragments = self
            .fragments
            .lock()
            .lock_or_die("persistent_store.fragments");
        fragments
            .keys()
            .filter(|(cid, _)| *cid == target)
            .map(|(_, idx)| *idx)
            .collect()
    }

    fn snapshot_pools(&self) -> Vec<crate::pool::AffinityPool> {
        // Read from the cached ArcSwap rather than re-walking the
        // DashMap on every call. Hot path: gateway::write_impl runs
        // this once per PUT.
        (**self.pools_snapshot.load()).clone()
    }

    fn snapshot_pools_arc(&self) -> std::sync::Arc<Vec<crate::pool::AffinityPool>> {
        self.pools_snapshot.load_full()
    }

    fn add_pool_checked(&mut self, pool: crate::pool::AffinityPool) -> Result<(), String> {
        if self.pools.contains_key(&pool.name) {
            return Err(format!("pool {} already exists", pool.name));
        }
        let name = pool.name.clone();
        self.pools.insert(name, pool);
        self.refresh_pools_snapshot();
        if let Err(e) = save_pools(&self.pools_path, &self.pools) {
            tracing::warn!(error = %e, "persist pools.json failed (add_pool_checked)");
        }
        Ok(())
    }

    fn set_pool_durability(
        &mut self,
        pool_name: &str,
        strategy: crate::pool::DurabilityStrategy,
    ) -> Result<(), String> {
        {
            let mut pool = self
                .pools
                .get_mut(pool_name)
                .ok_or_else(|| format!("pool {pool_name} not found"))?;
            if !crate::crush_placement_kernel::can_change_pool_durability(pool.used_bytes) {
                return Err(format!(
                    "pool {pool_name} is non-empty (used_bytes={}); durability \
                     change while data exists requires a separate migration plan",
                    pool.used_bytes
                ));
            }
            pool.durability = strategy;
        }
        self.refresh_pools_snapshot();
        if let Err(e) = save_pools(&self.pools_path, &self.pools) {
            tracing::warn!(error = %e, "persist pools.json failed (set_pool_durability)");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_common::tenancy::KeyEpoch;
    use std::path::PathBuf;

    pub(super) fn test_envelope(key: u8) -> Envelope {
        Envelope {
            ciphertext: vec![key; 256],
            auth_tag: [0xAA; 16],
            nonce: [0xBB; 12],
            system_epoch: KeyEpoch(1),
            tenant_epoch: None,
            tenant_wrapped_material: None,
            chunk_id: ChunkId([key; 32]),
        }
    }

    /// A fragment with these bytes, of a chunk sealed as `test_envelope`.
    pub(super) fn part(id: ChunkId, bytes: Vec<u8>) -> Envelope {
        Envelope {
            ciphertext: bytes,
            chunk_id: id,
            ..test_envelope(0)
        }
    }

    /// ADR-003 Rev 3, step 6: whatever the disks have counts, named or not, and also on a device
    /// that is away.
    #[test]
    fn all_that_is_under_a_retired_key_is_counted() {
        let dir = tempfile::tempdir().unwrap();
        let under = |key: u8, epoch: u64| Envelope {
            system_epoch: KeyEpoch(epoch),
            auth_tag: [u8::try_from(epoch).unwrap(); 16],
            ..part(ChunkId([key; 32]), vec![key; 5000])
        };
        let store = open_devices(dir.path(), &["a", "b"]);
        store.write_chunk(under(1, 1), "default").unwrap();
        store.write_chunk(under(2, 3), "default").unwrap();
        // Two sets of one fragment.
        store.write_fragment(0, under(3, 1), "default").unwrap();
        store.write_fragment(0, under(3, 2), "default").unwrap();
        store.write_fragment(4, under(3, 3), "default").unwrap();
        // The bytes of this one are elsewhere.
        store.register_ec_chunk(&under(4, 1), "default").unwrap();
        let slab = store.write_fragment(1, under(5, 0), "default");
        slab.unwrap();

        let has = |store: &PersistentChunkStore, up_to| {
            let found = store.sealed_under(up_to).unwrap();
            (found.parts.values().sum::<u64>(), found.of_slabs)
        };
        assert_eq!(has(&store, 0), (0, 1));
        assert_eq!(has(&store, 1), (2, 1));
        assert_eq!(has(&store, 2), (3, 1));
        assert_eq!(has(&store, 3), (5, 1));
        // Nothing refers to it any more, but it is there.
        store.decrement_refcount(&ChunkId([1; 32])).unwrap();
        assert_eq!(has(&store, 1), (2, 1));
        store.flush().unwrap();
        drop(store);

        for there in [["!a", "b"], ["a", "!b"], ["a", "b"]] {
            let store = open_devices(dir.path(), &there);
            assert_eq!(has(&store, 2), (3, 1), "{there:?}");
        }
    }

    /// Group commit (b.2 follow-up): per-write `device.sync()`
    /// serializes concurrent writes through the kernel fsync, so two
    /// fabric receivers landing fragments on the same node can't
    /// proceed in parallel. Default mode (`sync_per_write=true`) keeps
    /// pre-fix behavior; runtime opts into group commit and spawns a
    /// periodic flush task.
    ///
    /// Pin the contract: when `sync_per_write` is false, `write_chunk`
    /// observes `dedup_check` / `extent_io` / `save_meta` but skips
    /// `device_sync`. Explicit `flush()` re-enables sync on demand.
    #[test]
    fn write_chunk_skips_device_sync_when_sync_per_write_disabled() {
        use prometheus::{HistogramOpts, HistogramVec};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let dev_path = dir.path().join("chunks.dev");
        let meta_path = dir.path().join("chunks.meta");

        let store = PersistentChunkStore::init(&dev_path, &meta_path, 64 * 1024 * 1024).unwrap();
        store.set_sync_per_write(false);

        let metric = Arc::new(
            HistogramVec::new(
                HistogramOpts::new(
                    "kiseki_chunk_persistent_write_phase_duration_seconds_test_gc",
                    "test",
                )
                .buckets(vec![0.0001, 0.001, 0.01, 0.1, 1.0]),
                &["phase"],
            )
            .unwrap(),
        );
        store.set_write_phase_metric(Arc::clone(&metric));

        // Group-commit write — should observe extent_io + save_meta
        // but NOT device_sync.
        store.write_chunk(test_envelope(0xA5), "default").unwrap();

        let extent_count = metric.with_label_values(&["extent_io"]).get_sample_count();
        assert!(
            extent_count >= 1,
            "extent_io still observed (got {extent_count})"
        );

        let sync_count = metric
            .with_label_values(&["device_sync"])
            .get_sample_count();
        assert_eq!(
            sync_count, 0,
            "device_sync must NOT observe when sync_per_write=false (group commit) — \
             got {sync_count}; the per-write fsync is what serializes concurrent writers \
             through the kernel and must be deferred to the background flush task",
        );

        // Explicit flush — sync now happens and we expect device_sync
        // to fire here as a separate observation path. Today flush()
        // calls device.sync() directly; if a future refactor moves
        // that observation, this assertion needs updating.
        store.flush().unwrap();
    }

    /// 2026-05-04 perf sweep step b.2: every `write_chunk` must observe
    /// each phase histogram so `/metrics` reflects where the call's
    /// time actually goes. Pin the contract — without this, fixing
    /// the dominant phase (likely `save_meta` from its O(N) JSON
    /// rewrite) would have no signal to validate against.
    #[test]
    fn write_chunk_observes_each_phase_when_metric_is_wired() {
        use prometheus::{HistogramOpts, HistogramVec};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let dev_path = dir.path().join("chunks.dev");
        let meta_path = dir.path().join("chunks.meta");

        let store = PersistentChunkStore::init(&dev_path, &meta_path, 64 * 1024 * 1024).unwrap();

        let metric = Arc::new(
            HistogramVec::new(
                HistogramOpts::new(
                    "kiseki_chunk_persistent_write_phase_duration_seconds_test",
                    "test",
                )
                .buckets(vec![0.0001, 0.001, 0.01, 0.1, 1.0]),
                &["phase"],
            )
            .unwrap(),
        );
        store.set_write_phase_metric(Arc::clone(&metric));

        let env = test_envelope(0x42);
        store.write_chunk(env, "default").unwrap();

        for phase in ["dedup_check", "extent_io", "save_meta", "device_sync"] {
            let count = metric.with_label_values(&[phase]).get_sample_count();
            assert!(
                count >= 1,
                "kiseki_chunk_persistent_write_phase_duration_seconds{{phase={phase}}} \
                 must observe at least one sample after a write_chunk (got {count})",
            );
        }
    }

    #[test]
    fn write_and_read_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let dev_path = dir.path().join("chunks.dev");
        let meta_path = dir.path().join("chunks.meta");

        let store = PersistentChunkStore::init(&dev_path, &meta_path, 64 * 1024 * 1024).unwrap();

        let env = test_envelope(0x42);
        let chunk_id = env.chunk_id;
        assert!(store.write_chunk(env, "default").unwrap());

        let read_back = store.read_chunk(&chunk_id).unwrap();
        assert_eq!(read_back.ciphertext, vec![0x42u8; 256]);
        assert_eq!(read_back.auth_tag, [0xAA; 16]);
        assert_eq!(read_back.nonce, [0xBB; 12]);
        assert_eq!(read_back.system_epoch, KeyEpoch(1));
    }

    #[test]
    fn chunks_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let dev_path = dir.path().join("chunks.dev");
        let meta_path = dir.path().join("chunks.meta");

        let chunk_id;
        {
            let store =
                PersistentChunkStore::init(&dev_path, &meta_path, 64 * 1024 * 1024).unwrap();
            let env = test_envelope(0x99);
            chunk_id = env.chunk_id;
            store.write_chunk(env, "pool-a").unwrap();
        }

        // Reopen.
        {
            let store = PersistentChunkStore::open(&dev_path, &meta_path).unwrap();
            let read_back = store.read_chunk(&chunk_id).unwrap();
            assert_eq!(read_back.ciphertext, vec![0x99u8; 256]);
            assert_eq!(read_back.chunk_id, chunk_id);
        }
    }

    /// What is on the disks of a server that is killed now: the files as they
    /// are while the store is open. To close it would save more.
    pub(super) fn killed(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
        fn copy(from: &Path, to: &Path) {
            if from.is_file() {
                std::fs::copy(from, to).unwrap();
                return;
            }
            std::fs::create_dir(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                copy(&entry.path(), &to.join(entry.file_name()));
            }
        }
        let to = dir.join(name);
        std::fs::create_dir(&to).unwrap();
        copy(&dir.join("dev"), &to.join("dev"));
        copy(&dir.join("meta"), &to.join("meta"));
        (to.join("dev"), to.join("meta"))
    }

    pub(super) fn as_the_server_runs_it(dir: &Path) -> PersistentChunkStore {
        let (dev, meta) = (dir.join("dev"), dir.join("meta"));
        let store = PersistentChunkStore::init(&dev, &meta, 64 * 1024 * 1024).unwrap();
        store.set_sync_per_write(false);
        store
    }

    /// I-L5, I-C8. The server syncs the device a few times per second, not with
    /// each write. When it is killed, the space map on the device is older than
    /// the records. What was stored is there, and nothing is put over it.
    #[test]
    fn a_kill_does_not_give_away_the_space_of_a_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let (chunk, fragment) = (test_envelope(0x11), ChunkId([0x22; 32]));
        let store = as_the_server_runs_it(dir.path());
        store.write_chunk(chunk.clone(), "p").unwrap();
        store
            .write_fragment(1, part(fragment, vec![0x22; 256]), "p")
            .unwrap();

        let opened: [fn(&Path, &Path) -> PersistentChunkStore; 2] = [
            |dev, meta| PersistentChunkStore::open(dev, meta).unwrap(),
            |dev, meta| {
                let device = FileBackedDevice::open(dev).unwrap();
                PersistentChunkStore::from_device(std::sync::Arc::new(device), meta).unwrap()
            },
        ];
        for (n, open) in (0x33..).zip(opened) {
            let (dev, meta) = killed(dir.path(), &n.to_string());
            let store = open(&dev, &meta);
            store.set_sync_per_write(false);
            let new = test_envelope(n);
            store.write_chunk(new.clone(), "p").unwrap();
            for there in [&chunk, &new] {
                let read = store.read_chunk(&there.chunk_id).unwrap();
                assert!(read.ciphertext == there.ciphertext, "another chunk's bytes");
            }
            let read = store.read_fragment(&fragment, 1, None).unwrap().ciphertext;
            assert!(read == [0x22; 256], "another chunk's bytes");
        }
    }

    /// I-C8. A record that was replaced or removed can be back after a power
    /// loss, until its change is synced. Its space is not used before that.
    #[test]
    fn space_is_used_again_only_after_its_record_is_gone_from_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = as_the_server_runs_it(dir.path());
        let ids = [0x41, 0x42, 0x43].map(|b| ChunkId([b; 32]));
        store.write_chunk(test_envelope(0x44), "p").unwrap();
        for id in &ids {
            store
                .write_fragment(1, part(*id, vec![1; 256]), "p")
                .unwrap();
        }
        store.flush().unwrap();
        let (used, _) = store.device.capacity();

        store
            .write_fragment(1, part(ids[0], vec![2; 256]), "p")
            .unwrap();
        assert!(store.delete_fragment(&ids[1], 1).unwrap());
        assert!(store.delete_chunk_force(&ids[2]).unwrap());
        assert!(store.delete_chunk_force(&ChunkId([0x44; 32])).unwrap());
        let block = used / 4;
        assert_eq!(store.device.capacity().0, used + block, "given out again");
        store.flusher().flush().unwrap();
        assert_eq!(store.device.capacity().0, used - 3 * block);
        assert_eq!(
            store.read_fragment(&ids[0], 1, None).unwrap().ciphertext,
            [2; 256]
        );
    }

    /// I-C2. Two changes of a count are stored in the order in which they are
    /// made. What is stored is what the next start goes by.
    #[test]
    fn the_stored_count_is_the_one_in_memory() {
        const WRITERS: u64 = 8;
        const ROUNDS: u64 = 200;
        let dir = tempfile::tempdir().unwrap();
        let store = as_the_server_runs_it(dir.path());
        let chunk = test_envelope(0x51);
        store.write_chunk(chunk.clone(), "p").unwrap();
        let mut wrong = 0;
        for _ in 0..ROUNDS {
            std::thread::scope(|s| {
                for _ in 0..WRITERS {
                    s.spawn(|| store.try_increment_if_exists(&chunk.chunk_id).unwrap());
                }
            });
            let count = store.meta.iter_chunks().unwrap()[0].refcount;
            wrong += u32::from(count != store.refcount(&chunk.chunk_id).unwrap());
        }
        assert_eq!(wrong, 0, "of {ROUNDS} rounds");
        let count = store.refcount(&chunk.chunk_id).unwrap();
        assert_eq!(count, 1 + WRITERS * ROUNDS);
    }

    /// I-C8. The same for where a fragment is: while one writer has stored its
    /// record and memory does not say so yet, the next one waits.
    #[test]
    fn a_fragment_is_replaced_by_one_writer_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let store = as_the_server_runs_it(dir.path());
        let id = ChunkId([0x52; 32]);
        let stored = || {
            let records = store.meta.iter_fragments().unwrap();
            records.first().map(|r| r.extent_offset)
        };
        std::thread::scope(|s| {
            let memory = store.fragments.lock().unwrap();
            s.spawn(|| store.write_fragment(1, part(id, vec![1; 64]), "p").unwrap());
            while stored().is_none() {
                std::thread::yield_now();
            }
            let first = stored();
            s.spawn(|| store.write_fragment(1, part(id, vec![2; 64]), "p").unwrap());
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert_eq!(stored(), first);
            drop(memory);
        });
        let there = store.fragments.lock().unwrap()[&(id, 1)][0].extent();
        assert_eq!(stored(), Some(there.offset));
    }

    pub(super) type Devices = Vec<Result<std::sync::Arc<dyn DeviceBackend>, String>>;

    /// The devices of these names, new ones made with 32 MiB. One whose name
    /// begins with '!' does not open.
    pub(super) fn devices(dir: &Path, names: &[&str]) -> Devices {
        let open = |name: &&str| {
            let path = dir.join(name);
            if name.starts_with('!') {
                return Err(format!("{name} does not open"));
            }
            let device = FileBackedDevice::open(&path);
            let device = device.or_else(|_| FileBackedDevice::init(&path, 32 << 20));
            Ok(std::sync::Arc::new(device.unwrap()) as _)
        };
        names.iter().map(open).collect()
    }

    /// Five chunks, one of them with a part on each of the two devices.
    pub(super) fn chunks_on_two_devices() -> Vec<Envelope> {
        let sizes = (1..=5u8).zip([20 << 20, 14 << 20, 300, 3 << 20, 1 << 20]);
        let chunk = |(n, bytes)| Envelope {
            ciphertext: vec![n; bytes],
            ..test_envelope(n)
        };
        sizes.map(chunk).collect()
    }

    /// Which of `chunks` the store has. What it has is right.
    pub(super) fn there(store: &PersistentChunkStore, chunks: &[Envelope]) -> Vec<u8> {
        let has = |c: &&Envelope| match store.read_chunk(&c.chunk_id) {
            Ok(read) => {
                assert!(read.ciphertext == c.ciphertext, "another chunk's bytes");
                true
            }
            Err(ChunkError::NotFound(_)) => false,
            Err(e) => panic!("{e}"),
        };
        let here: Vec<u8> = chunks.iter().filter(has).map(|c| c.chunk_id.0[0]).collect();
        let mut listed: Vec<u8> = store.list_chunk_ids().iter().map(|id| id.0[0]).collect();
        listed.retain(|n| chunks.iter().any(|c| c.chunk_id.0[0] == *n));
        listed.sort_unstable();
        let has = |c: &&Envelope| {
            let n = c.chunk_id.0[0];
            here.contains(&n) || !store.list_fragments(&c.chunk_id).is_empty()
        };
        let any: Vec<u8> = chunks.iter().filter(has).map(|c| c.chunk_id.0[0]).collect();
        assert_eq!(listed, any, "the search for orphans goes by this list");
        here
    }

    /// I-C8, I-D1. A device keeps its place in whatever order it is given, and
    /// also while it is gone. Nothing is written over what a device that is
    /// gone will bring back, on that device or on another.
    #[test]
    fn a_device_that_is_gone_comes_back_with_its_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let open = |names: &[&str]| {
            let store = PersistentChunkStore::from_devices(
                devices(dir.path(), names),
                &dir.path().join("meta"),
            );
            store.unwrap()
        };
        let chunks = chunks_on_two_devices();
        let used = {
            let store = open(&["a", "b"]);
            for chunk in &chunks {
                store.write_chunk(chunk.clone(), "p").unwrap();
            }
            for (n, chunk) in (1u32..).zip(&chunks[1..]) {
                store
                    .write_fragment(n, part(chunk.chunk_id, vec![9; 64]), "p")
                    .unwrap();
            }
            store.flush().unwrap();
            store.device.capacity().0
        };
        assert_eq!(there(&open(&["b", "a"]), &chunks), [1, 2, 3, 4, 5]);

        let store = open(&["b", "!a"]);
        let here = there(&store, &chunks);
        assert!(!here.contains(&1), "a part of it is gone");
        assert!((1..4).contains(&here.len()), "both have some: {here:?}");
        let gone: Vec<&Envelope> = (chunks.iter())
            .filter(|c| !here.contains(&c.chunk_id.0[0]))
            .collect();
        // One is repaired, and new ones take what is free.
        assert!(store.write_chunk(gone[1].clone(), "p").unwrap());
        let mut new = Vec::new();
        for n in 0x80.. {
            let chunk = Envelope {
                ciphertext: vec![n; 1 << 20],
                ..test_envelope(n)
            };
            if store.write_chunk(chunk.clone(), "p").is_err() {
                break;
            }
            new.push(chunk);
        }
        assert_ne!(new.len(), 0);
        drop(store);

        // A third one that is new comes last, wherever it is given.
        let store = open(&["c", "a", "b"]);
        assert_eq!(there(&store, &chunks), [1, 2, 3, 4, 5]);
        assert_eq!(there(&store, &new).len(), new.len());
        for (n, chunk) in (1u32..).zip(&chunks[1..]) {
            assert_eq!(
                store
                    .read_fragment(&chunk.chunk_id, n, None)
                    .unwrap()
                    .ciphertext,
                [9; 64]
            );
        }
        // The repaired one's old place is free, and nothing else.
        for chunk in &new {
            store
                .change_record(&chunk.chunk_id, |r| {
                    r.refcount = 0;
                    Ok(())
                })
                .unwrap();
        }
        let mut store = store;
        assert_eq!(store.gc(), new.len() as u64);
        assert_eq!(store.device.capacity().0, used);

        // The new one has the most space, and is known from now on.
        store.write_chunk(new[0].clone(), "p").unwrap();
        store.flush().unwrap();
        drop(store);
        let store = open(&["c", "b", "a"]);
        assert_eq!(there(&store, &chunks), [1, 2, 3, 4, 5]);
        assert_eq!(there(&store, &new[..1]).len(), 1);
    }

    pub(super) fn open_devices(dir: &Path, names: &[&str]) -> PersistentChunkStore {
        let devices = devices(dir, names);
        let store = PersistentChunkStore::from_devices(devices, &dir.join("meta")).unwrap();
        store.set_sync_per_write(false);
        store
    }

    /// Two chunks with a part of 16 MiB on each of two devices, which have
    /// space for five parts. The first one is held.
    fn chunks_on_both_devices(dir: &Path) -> Vec<Envelope> {
        for name in ["a", "b"] {
            FileBackedDevice::init(&dir.join(name), 88 << 20).unwrap();
        }
        let mut store = open_devices(dir, &["a", "b"]);
        let chunk = |n| Envelope {
            ciphertext: vec![n; 32 << 20],
            ..test_envelope(n)
        };
        let chunks = vec![chunk(1), chunk(2)];
        for chunk in &chunks {
            store.write_chunk(chunk.clone(), "p").unwrap();
        }
        store
            .set_retention_hold(&chunks[0].chunk_id, "legal")
            .unwrap();
        store.flush().unwrap();
        chunks
    }

    /// I-A8: they are added up some at a time, and none is left out.
    #[tokio::test]
    async fn many_audit_segments_are_all_added_up() {
        let dir = tempfile::tempdir().unwrap();
        FileBackedDevice::init(&dir.path().join("a"), 88 << 20).unwrap();
        let store = open_devices(dir.path(), &["a"]);
        for index in 0..600 {
            let one = test_envelope(1);
            store.write_fragment(index, one, AUDIT_SEGMENTS).unwrap();
        }
        let store = crate::async_ops::SyncBridge::new(store);
        let on = crate::AsyncChunkOps::segments_on_devices(&store).await;
        let taken: Vec<_> = on.iter().map(|d| d.taken).collect();
        assert_eq!(taken, [600 * 4096]);
    }

    /// I-A8, ADR-009 §4: what the audit log's segments take is measured, until it is free.
    #[test]
    fn what_audit_segments_take_is_told_for_each_device() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b"] {
            FileBackedDevice::init(&dir.path().join(name), 88 << 20).unwrap();
        }
        let store = open_devices(dir.path(), &["a", "b"]);
        let of = |n: u8, bytes: usize| Envelope {
            ciphertext: vec![n; bytes],
            ..test_envelope(n)
        };
        store.write_chunk(of(1, 5 << 20), "default").unwrap();
        store.write_fragment(0, of(2, 5 << 20), "default").unwrap();
        let taken = |store: &PersistentChunkStore| -> Vec<u64> {
            let on = store.on_devices(&store.segments());
            on.iter().map(|d| d.taken).collect()
        };
        assert_eq!(taken(&store), [0, 0], "others are not counted");

        // More than one extent, a fragment, and less than a block.
        store.write_chunk(of(3, 20 << 20), AUDIT_SEGMENTS).unwrap();
        store
            .write_fragment(1, of(4, 1 << 20), AUDIT_SEGMENTS)
            .unwrap();
        store.write_fragment(2, of(4, 100), AUDIT_SEGMENTS).unwrap();
        store
            .register_ec_chunk(&of(4, 1 << 20), AUDIT_SEGMENTS)
            .unwrap();
        let before = taken(&store);
        assert!(before.iter().all(|t| *t > 0), "on both: {before:?}");
        let all: u64 = before.iter().sum();
        assert!(all >= (21 << 20) + 4096, "whole blocks: {all}");
        assert!(all < 22 << 20, "each once: {all}");
        store.flush().unwrap();
        drop(store);

        let mut store = open_devices(dir.path(), &["a", "b"]);
        assert_eq!(taken(&store), before, "also after a restart");
        let ids = store.on_devices(&store.segments());
        let devices = store.device.device_breakdown();
        let same = ids.iter().zip(&devices);
        assert!(same.clone().all(|(on, d)| on.device_id == d.device_id));
        assert!(same.clone().all(|(on, d)| on.total == d.total_bytes));
        assert!(ids.iter().all(|on| on.goes_here), "files are all alike");
        let id = of(3, 0).chunk_id;
        store.decrement_refcount(&id).unwrap();
        assert_eq!(
            taken(&store),
            before,
            "nobody wants it, and it is still there"
        );
        assert_eq!(store.gc(), 1);
        let after: u64 = taken(&store).iter().sum();
        assert!(((1 << 20)..(2 << 20)).contains(&after), "{after}");
        // Two pieces, and nothing is kept of what is gone.
        assert_eq!(store.segments.lock().unwrap().len(), 2);
        // An id that another tenant's chunk has now does not count.
        store.write_chunk(of(3, 20 << 20), "default").unwrap();
        assert_eq!(taken(&store).iter().sum::<u64>(), after);
    }

    /// ADR-009 §4: segments go where the most room is, and are not in the way on fast disks.
    #[test]
    fn the_tier_with_the_most_bytes_is_the_roomiest() {
        use kiseki_block::DetectedMedium::{Hdd, NvmeSsd, SataSsd};
        let of = |medium, total_bytes| DeviceUsage {
            takes_data: true,
            device_id: [0; 16],
            medium,
            used_bytes: total_bytes / 2,
            total_bytes,
        };
        let disks = [of(NvmeSsd, 20), of(Hdd, 15), of(SataSsd, 9), of(Hdd, 15)];
        assert_eq!(roomiest(&disks), Some(StorageTier::Cold));
        assert_eq!(roomiest(&disks[..3]), Some(StorageTier::Fast));
        assert_eq!(roomiest(&[]), None);
    }

    /// I-D1. What is left of a chunk is free as soon as the chunk is stored
    /// again, or the repair of the next one finds the device full.
    #[test]
    fn a_repair_uses_the_space_of_what_it_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let chunks = chunks_on_both_devices(dir.path());
        let mut store = open_devices(dir.path(), &["a"]);
        assert_eq!(there(&store, &chunks), [] as [u8; 0]);
        for chunk in &chunks {
            assert!(store.write_chunk(chunk.clone(), "p").unwrap());
        }
        assert_eq!(there(&store, &chunks), [1, 2]);
        store.flush().unwrap();
        let used = store.device.capacity().0;
        assert!(used < 65 << 20, "four parts, not {used}");
        // A hold is for the chunk, not for one copy of it.
        let held = &chunks[0].chunk_id;
        assert!(store.reclaim(held).is_err());
        store.release_retention_hold(held, "legal").unwrap();
        assert!(store.reclaim(held).unwrap());
    }

    /// I-C2b. A hold is set and released while the device of the chunk is gone, and that lasts.
    #[test]
    fn a_hold_does_not_need_the_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let chunks = chunks_on_both_devices(dir.path());
        let (first, second) = (chunks[0].chunk_id, chunks[1].chunk_id);
        let mut store = open_devices(dir.path(), &["a"]);
        store.release_retention_hold(&first, "legal").unwrap();
        store.set_retention_hold(&second, "case").unwrap();
        assert_eq!(store.kept_of_away(&first), (1, Vec::new()));
        store.flush().unwrap();
        drop(store);

        let mut store = open_devices(dir.path(), &["a", "b"]);
        assert_eq!(there(&store, &chunks), [1, 2]);
        assert!(store.reclaim(&second).is_err());
        assert!(store.reclaim(&first).unwrap());
        let unknown = store.set_retention_hold(&ChunkId([9; 32]), "case");
        assert!(matches!(unknown, Err(ChunkError::NotFound(_))));
    }

    /// I-C2b. What is deleted while its device is gone does not come back with
    /// the device, and what was left of it on the other one is free.
    #[test]
    fn what_is_deleted_without_its_device_does_not_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let chunks = chunks_on_both_devices(dir.path());
        let ids: Vec<ChunkId> = (0x90..0x94).map(|b| ChunkId([b; 32])).collect();
        let store = open_devices(dir.path(), &["a", "b"]);
        for id in &ids {
            store
                .write_fragment(1, part(*id, vec![9; 1 << 20]), "p")
                .unwrap();
        }
        store.flush().unwrap();
        drop(store);

        let mut store = open_devices(dir.path(), &["a"]);
        assert!(store.reclaim(&chunks[0].chunk_id).is_err(), "it is held");
        for chunk in &chunks {
            assert!(store.delete_chunk_force(&chunk.chunk_id).unwrap());
            assert!(!store.delete_chunk_force(&chunk.chunk_id).unwrap());
        }
        let gone = ids.iter().filter(|id| !store.holds_fragment(id, 1)).count();
        assert!((1..ids.len()).contains(&gone), "both have some: {gone}");
        for (n, id) in ids.iter().enumerate() {
            let mut delete = || match n / 2 {
                0 => store.delete_fragment(id, 1).unwrap(),
                _ => store.delete_chunk_force(id).unwrap(),
            };
            assert!(delete());
            assert!(!delete());
        }
        store.flush().unwrap();
        assert_eq!(store.device.capacity().0, 0);
        drop(store);
        let store = open_devices(dir.path(), &["a", "b"]);
        assert_eq!(there(&store, &chunks), [] as [u8; 0]);
        assert_eq!(store.device.capacity().0, 0);
    }

    /// The writer of an EC chunk has a record without bytes. A whole copy that
    /// comes later leaves its references and holds as they are.
    #[test]
    fn a_record_keeps_its_holds_when_the_bytes_come() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = as_the_server_runs_it(dir.path());
        let env = test_envelope(0x62);
        let (id, len) = (env.chunk_id, env.ciphertext.len() as u64);
        store.add_pool(AffinityPool {
            name: "p".into(),
            capacity_bytes: 1 << 30,
            ..Default::default()
        });
        for _ in 0..2 {
            store.register_ec_chunk(&env, "p").unwrap();
        }
        store.set_retention_hold(&id, "case").unwrap();
        let used = |store: &PersistentChunkStore| store.pools.get("p").unwrap().used_bytes;
        assert_eq!(used(&store), 0);
        assert!(store.write_chunk(env.clone(), "p").unwrap());
        assert_eq!((store.refcount(&id).unwrap(), used(&store)), (3, len));
        store.write_chunk(test_envelope(0x63), "p").unwrap();
        for _ in 0..3 {
            store.decrement_refcount(&id).unwrap();
        }
        assert_eq!(store.gc(), 0, "it is held");
        store.release_retention_hold(&id, "case").unwrap();
        assert_eq!((store.gc(), used(&store)), (1, len));

        // A record that never had bytes takes none away.
        let bare = test_envelope(0x64);
        store.register_ec_chunk(&bare, "p").unwrap();
        assert!(store.delete_chunk_force(&bare.chunk_id).unwrap());
        assert_eq!(used(&store), len);
        store.register_ec_chunk(&bare, "p").unwrap();
        store.decrement_refcount(&bare.chunk_id).unwrap();
        assert_eq!((store.gc(), used(&store)), (1, len));
    }

    /// I-L5. Content that is stored again after a key rotation has other bytes
    /// under the same id. A node keeps what it had of the chunk, also after a
    /// restart, and all of it goes with the chunk.
    #[test]
    fn a_fragment_takes_no_other_sets_place() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open_devices(dir.path(), &["a"]);
        let id = ChunkId([0x95; 32]);
        let sealed = |key: u8, bytes: u8| Envelope {
            ciphertext: vec![bytes; 1 << 20],
            auth_tag: [key; 16],
            nonce: [key; 12],
            system_epoch: KeyEpoch(u64::from(key)),
            tenant_epoch: Some(KeyEpoch(9)),
            tenant_wrapped_material: Some(vec![key; 8]),
            chunk_id: id,
        };
        let (before, after) = (sealed(1, 0x11), sealed(2, 0x22));
        for f in [&after, &before, &after] {
            store.write_fragment(3, f.clone(), "p").unwrap();
        }
        store.flush().unwrap();
        let two = store.device.capacity().0;
        assert!(two < 3 << 20, "the second of a set takes the first's place");
        for opened in 0..2 {
            let read = |set| store.read_fragment(&id, 3, set).unwrap();
            assert_eq!(read(Some([1; 16])), before);
            assert_eq!(read(Some([2; 16])), after);
            assert_eq!(read(None), after, "the newest key");
            assert!(store.read_fragment(&id, 3, Some([3; 16])).is_err());
            let mut sets = store.fragment_sets(&id, 3);
            sets.sort_unstable();
            let sets: Vec<_> = sets.iter().map(|s| s.set).collect();
            assert_eq!(sets, [[1; 16], [2; 16]], "{opened}");
            assert_eq!(store.list_fragments(&id), [3]);
            // F-D7: the search for orphans has to hear of it.
            assert_eq!(store.list_chunk_ids(), [id]);
            drop(store);
            store = open_devices(dir.path(), &["a"]);
        }
        assert!(store.delete_fragment(&id, 3).unwrap());
        assert!(!store.holds_fragment(&id, 3));
        for f in [before, after] {
            store.write_fragment(3, f, "p").unwrap();
        }
        assert!(store.delete_chunk_force(&id).unwrap());
        store.flush().unwrap();
        assert_eq!(store.device.capacity().0, 0);
        drop(store);
        let store = open_devices(dir.path(), &["a"]);
        assert!(!store.holds_fragment(&id, 3));
    }

    /// Space that nothing names is free after the next start.
    #[test]
    fn space_that_no_record_names_is_free_at_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let store = as_the_server_runs_it(dir.path());
        store.write_chunk(test_envelope(0x61), "p").unwrap();
        let used = store.device.capacity().0;
        // A write that stopped before its record.
        store.device.alloc(1 << 20).unwrap();
        store.flush().unwrap();
        assert!(store.device.capacity().0 > used);
        let (dev, meta) = killed(dir.path(), "after");
        let store = PersistentChunkStore::open(&dev, &meta).unwrap();
        assert_eq!(store.device.capacity().0, used);
    }

    /// I-C8. Where the records and the devices cannot belong together, nothing
    /// is opened: the next write would go over what the devices hold.
    #[test]
    fn a_store_does_not_open_with_devices_of_another() {
        let dir = tempfile::tempdir().unwrap();
        let open = |names: &[&str], meta: &str| {
            let devices = devices(dir.path(), names);
            PersistentChunkStore::from_devices(devices, &dir.path().join(meta))
        };
        let refused = |names: &[&str], meta: &str| match open(names, meta) {
            Ok(_) => panic!("{names:?} with {meta}"),
            Err(e) => e.to_string(),
        };
        let first = refused(&["a", "!b"], "one");
        assert!(first.contains("!b does not open"), "{first}");
        for (device, meta) in [("a", "one"), ("c", "two")] {
            let store = open(&[device], meta).unwrap();
            store.write_chunk(test_envelope(1), "p").unwrap();
            store.flush().unwrap();
        }
        // The disk with the records is not mounted.
        assert!(refused(&["a"], "nothing").contains("holds data"));
        assert!(refused(&["a", "c"], "one").contains("holds data"));
        let none = refused(&["!a"], "one");
        assert!(none.contains("none of the 1 devices"), "{none}");
        assert!(none.contains("!a does not open"), "{none}");
        assert_eq!(
            there(&open(&["a", "!b"], "one").unwrap(), &[test_envelope(1)]),
            [1]
        );
    }

    /// A device that cannot sync as long as it is told so.
    pub(super) struct Unsynced(
        pub(super) FileBackedDevice,
        pub(super) std::sync::atomic::AtomicBool,
    );

    impl DeviceBackend for Unsynced {
        fn alloc(&self, size: u64) -> Result<Extent, kiseki_block::AllocError> {
            self.0.alloc(size)
        }
        fn write(&self, at: &Extent, data: &[u8]) -> Result<(), kiseki_block::BlockError> {
            self.0.write(at, data)
        }
        fn read(&self, at: &Extent) -> Result<Vec<u8>, kiseki_block::BlockError> {
            self.0.read(at)
        }
        fn free(&self, at: &Extent) -> Result<(), kiseki_block::AllocError> {
            self.0.free(at)
        }
        fn keep_only(&self, extents: &[Extent]) -> Corrected {
            self.0.keep_only(extents)
        }
        fn sync(&self) -> Result<(), kiseki_block::BlockError> {
            if self.1.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(kiseki_block::BlockError::NotInitialized);
            }
            self.0.sync()
        }
        fn capacity(&self) -> (u64, u64) {
            self.0.capacity()
        }
        fn characteristics(&self) -> &kiseki_block::DeviceCharacteristics {
            self.0.characteristics()
        }
        fn device_id(&self) -> [u8; 16] {
            self.0.device_id()
        }
        fn bitmap_bytes(&self) -> Vec<u8> {
            self.0.bitmap_bytes()
        }
    }

    /// I-C8. What was not synced may be undone: the space stays in use, and is
    /// free after the flush that succeeds.
    #[test]
    fn a_flush_that_fails_frees_nothing_and_forgets_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let device = FileBackedDevice::init(&dir.path().join("dev"), 64 << 20).unwrap();
        let device = std::sync::Arc::new(Unsynced(device, true.into()));
        let mut store =
            PersistentChunkStore::from_device(device.clone(), &dir.path().join("meta")).unwrap();
        store.set_sync_per_write(false);
        let id = test_envelope(0x71).chunk_id;
        store.write_chunk(test_envelope(0x71), "p").unwrap();
        assert!(store.delete_chunk_force(&id).unwrap());
        let (used, _) = device.capacity();
        assert!(store.flush().is_err());
        assert_eq!(device.capacity().0, used);
        device.1.store(false, std::sync::atomic::Ordering::SeqCst);
        store.flush().unwrap();
        assert_eq!(device.capacity().0, 0);
    }

    /// A full device with space that was released takes the next chunk.
    #[test]
    fn a_full_device_uses_what_was_released() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = as_the_server_runs_it(dir.path());
        let large = |n: u8| Envelope {
            ciphertext: vec![n; 8 << 20],
            ..test_envelope(n)
        };
        let full = (1..20).find(|n| store.write_chunk(large(*n), "p").is_err());
        assert!(full.is_some());
        assert!(store.delete_chunk_force(&ChunkId([1; 32])).unwrap());
        assert!(store.write_chunk(large(1), "p").unwrap());
        let read = store.read_chunk(&ChunkId([1; 32])).unwrap();
        assert!(read.ciphertext == large(1).ciphertext);
    }

    /// What is on the device has a checksum of its own, so another write's bytes
    /// pass it.
    #[test]
    fn a_chunk_of_another_length_is_not_the_answer() {
        let dir = tempfile::tempdir().unwrap();
        let store = as_the_server_runs_it(dir.path());
        let chunk = test_envelope(0x61);
        store.write_chunk(chunk.clone(), "p").unwrap();
        store
            .write_fragment(1, part(chunk.chunk_id, vec![1; 64]), "p")
            .unwrap();
        let at = store.chunks.lock().unwrap()[&chunk.chunk_id].extents[0];
        let fragment = store.fragments.lock().unwrap()[&(chunk.chunk_id, 1)][0].extent();
        for at in [at, fragment] {
            store.device.write(&at, &[0x62; 100]).unwrap();
        }
        let read = store.read_chunk(&chunk.chunk_id);
        assert!(matches!(read, Err(ChunkError::Io(_))), "{read:?}");
        let read = store.read_fragment(&chunk.chunk_id, 1, None);
        assert!(matches!(read, Err(ChunkError::Io(_))), "{read:?}");
    }

    /// Who loses the race to store a chunk has written it for nothing. Nobody
    /// else would ever free that space.
    #[test]
    fn a_lost_race_leaves_no_space_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let store = as_the_server_runs_it(dir.path());
        for n in 0..50 {
            std::thread::scope(|s| {
                for _ in 0..8 {
                    s.spawn(|| store.write_chunk(test_envelope(n), "p").unwrap());
                }
            });
        }
        let blocks = store.device.capacity().0 / 4096;
        assert_eq!(blocks, 50);
    }

    #[test]
    fn dedup_increments_refcount() {
        let dir = tempfile::tempdir().unwrap();
        let dev_path = dir.path().join("chunks.dev");
        let meta_path = dir.path().join("chunks.meta");

        let store = PersistentChunkStore::init(&dev_path, &meta_path, 64 * 1024 * 1024).unwrap();

        let env1 = test_envelope(0x10);
        let chunk_id = env1.chunk_id;
        assert!(store.write_chunk(env1, "default").unwrap()); // new write
        assert!(!store.write_chunk(test_envelope(0x10), "default").unwrap()); // dedup

        assert_eq!(store.refcount(&chunk_id).unwrap(), 2);
    }

    #[test]
    fn gc_frees_extents() {
        let dir = tempfile::tempdir().unwrap();
        let dev_path = dir.path().join("chunks.dev");
        let meta_path = dir.path().join("chunks.meta");

        let mut store =
            PersistentChunkStore::init(&dev_path, &meta_path, 64 * 1024 * 1024).unwrap();

        let env = test_envelope(0x20);
        let chunk_id = env.chunk_id;
        store.write_chunk(env, "default").unwrap();
        store.decrement_refcount(&chunk_id).unwrap();

        let freed = store.gc();
        assert_eq!(freed, 1);
        assert!(store.read_chunk(&chunk_id).is_err());
    }

    /// Review of the I-C2b build (H1): every chunk's free asks the fence,
    /// so a refusal partway through keeps the rest.
    #[test]
    fn a_refused_free_keeps_the_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let dev_path = dir.path().join("chunks.dev");
        let meta_path = dir.path().join("chunks.meta");
        let mut store =
            PersistentChunkStore::init(&dev_path, &meta_path, 64 * 1024 * 1024).unwrap();
        for b in [0x31u8, 0x32, 0x33] {
            let env = test_envelope(b);
            let id = env.chunk_id;
            store.write_chunk(env, "default").unwrap();
            store.decrement_refcount(&id).unwrap();
        }
        let allowed = std::cell::Cell::new(1u32);
        let freed = store.gc_fenced(&|free| {
            if allowed.get() == 0 {
                return false;
            }
            allowed.set(allowed.get() - 1);
            free();
            true
        });
        assert_eq!(freed, 1, "a chunk was freed after the fence refused");
        assert_eq!(store.gc(), 2, "the refused chunks are still there");
    }

    #[test]
    fn retention_hold_blocks_gc() {
        let dir = tempfile::tempdir().unwrap();
        let dev_path = dir.path().join("chunks.dev");
        let meta_path = dir.path().join("chunks.meta");

        let mut store =
            PersistentChunkStore::init(&dev_path, &meta_path, 64 * 1024 * 1024).unwrap();

        let env = test_envelope(0x30);
        let chunk_id = env.chunk_id;
        store.write_chunk(env, "default").unwrap();
        store.set_retention_hold(&chunk_id, "hipaa-7yr").unwrap();
        store.decrement_refcount(&chunk_id).unwrap();

        // GC should not remove — hold active.
        assert_eq!(store.gc(), 0);
        assert!(store.read_chunk(&chunk_id).is_ok());

        // Release hold → GC should remove.
        store
            .release_retention_hold(&chunk_id, "hipaa-7yr")
            .unwrap();
        assert_eq!(store.gc(), 1);
    }

    #[test]
    fn multiple_chunks_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let dev_path = dir.path().join("chunks.dev");
        let meta_path = dir.path().join("chunks.meta");

        {
            let store =
                PersistentChunkStore::init(&dev_path, &meta_path, 64 * 1024 * 1024).unwrap();
            for i in 0..50u8 {
                store.write_chunk(test_envelope(i), "default").unwrap();
            }
        }

        {
            let store = PersistentChunkStore::open(&dev_path, &meta_path).unwrap();
            for i in 0..50u8 {
                let env = store.read_chunk(&ChunkId([i; 32])).unwrap();
                assert_eq!(env.ciphertext, vec![i; 256]);
            }
        }
    }

    /// Bug 5 (GCP 2026-05-04): chunks larger than the bitmap allocator's
    /// per-extent cap (16 MiB) silently overran into adjacent extent
    /// space. Subsequent chunk writes overwrote the first chunk's data,
    /// surfacing as `kiseki_block::file: CRC mismatch — corruption` on
    /// every read.
    ///
    /// Contract: a chunk written to the store must round-trip
    /// byte-for-byte through `read_chunk`, regardless of size.
    #[test]
    fn write_chunk_larger_than_extent_cap_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let dev_path = dir.path().join("chunks.dev");
        let meta_path = dir.path().join("chunks.meta");

        let store = PersistentChunkStore::init(&dev_path, &meta_path, 256 * 1024 * 1024).unwrap();

        // 64 MiB chunk — exceeds the 16 MiB per-extent cap by 4×.
        let big_ciphertext: Vec<u8> = (0..64usize * 1024 * 1024)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        let env = Envelope {
            ciphertext: big_ciphertext.clone(),
            auth_tag: [0xAA; 16],
            nonce: [0xBB; 12],
            system_epoch: KeyEpoch(1),
            tenant_epoch: None,
            tenant_wrapped_material: None,
            chunk_id: ChunkId([0xC0; 32]),
        };
        let chunk_id = env.chunk_id;
        store.write_chunk(env, "default").unwrap();

        let read_back = store.read_chunk(&chunk_id).unwrap();
        assert_eq!(
            read_back.ciphertext.len(),
            big_ciphertext.len(),
            "ciphertext length mismatch after round-trip"
        );
        assert_eq!(
            read_back.ciphertext, big_ciphertext,
            "ciphertext bytes corrupted after round-trip"
        );
    }

    /// Bug 5 regression discovered during the 3rd GCP run: the
    /// multi-extent path panicked with "index out of bounds" when
    /// called with an empty payload (POSIX `touch` / `NFSv4` OPEN-CREATE
    /// on a zero-byte file). Empty chunks must skip device allocation
    /// and round-trip cleanly with empty ciphertext.
    #[test]
    fn write_chunk_with_empty_ciphertext_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let dev_path = dir.path().join("chunks.dev");
        let meta_path = dir.path().join("chunks.meta");

        let store = PersistentChunkStore::init(&dev_path, &meta_path, 64 * 1024 * 1024).unwrap();

        let env = Envelope {
            ciphertext: Vec::new(),
            auth_tag: [0xAA; 16],
            nonce: [0xBB; 12],
            system_epoch: KeyEpoch(1),
            tenant_epoch: None,
            tenant_wrapped_material: None,
            chunk_id: ChunkId([0xE0; 32]),
        };
        let chunk_id = env.chunk_id;
        store.write_chunk(env, "default").unwrap();
        let read_back = store.read_chunk(&chunk_id).unwrap();
        assert!(
            read_back.ciphertext.is_empty(),
            "empty chunk must round-trip empty"
        );
    }

    /// Bug 5 (sibling write): the GCP repro showed that writing a
    /// second chunk after a large one corrupts the first. This test
    /// reproduces that exact pattern.
    #[test]
    fn write_large_chunk_then_neighbor_does_not_corrupt_first() {
        let dir = tempfile::tempdir().unwrap();
        let dev_path = dir.path().join("chunks.dev");
        let meta_path = dir.path().join("chunks.meta");

        let store = PersistentChunkStore::init(&dev_path, &meta_path, 256 * 1024 * 1024).unwrap();

        let big: Vec<u8> = (0..40usize * 1024 * 1024)
            .map(|i| u8::try_from(i % 241).unwrap())
            .collect();
        let env_a = Envelope {
            ciphertext: big.clone(),
            auth_tag: [0xAA; 16],
            nonce: [0xBB; 12],
            system_epoch: KeyEpoch(1),
            tenant_epoch: None,
            tenant_wrapped_material: None,
            chunk_id: ChunkId([0xA1; 32]),
        };
        store.write_chunk(env_a, "default").unwrap();

        let env_b = Envelope {
            ciphertext: vec![0x77u8; 8 * 1024 * 1024],
            auth_tag: [0xCC; 16],
            nonce: [0xDD; 12],
            system_epoch: KeyEpoch(1),
            tenant_epoch: None,
            tenant_wrapped_material: None,
            chunk_id: ChunkId([0xB2; 32]),
        };
        store.write_chunk(env_b, "default").unwrap();

        let read_a = store.read_chunk(&ChunkId([0xA1; 32])).unwrap();
        assert_eq!(
            read_a.ciphertext, big,
            "first chunk corrupted by neighbor write"
        );
        let read_b = store.read_chunk(&ChunkId([0xB2; 32])).unwrap();
        assert_eq!(read_b.ciphertext, vec![0x77u8; 8 * 1024 * 1024]);
    }

    /// GH #38 — EC-4+2 fragment exceeds 16 MiB per-extent cap by 8 bytes.
    ///
    /// Reproduces the GCP 6-node `default` profile failure: every
    /// `NFSv4` write loops on
    /// `block alloc: request exceeds per-extent cap requested=16777224
    ///  max_per_extent=16777216` (a 16 MiB EC fragment plus the
    /// 8-byte per-extent header+CRC overhead from `FileBackedDevice`).
    /// The surface symptom is `quorum lost: only 1/4 replicas acked`
    /// because every EC fragment with `fragment_index > 0` returns
    /// `Status::unavailable`.
    ///
    /// Contract: `write_fragment` must accept a 16 MiB fragment
    /// payload (the upper bound for an EC-4+2 split of the 64 MiB
    /// `MAX_PLAINTEXT_PER_CHUNK`) and `read_fragment` must return
    /// the same bytes verbatim.
    #[test]
    fn write_fragment_at_max_ec_shard_size_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let dev_path = dir.path().join("chunks.dev");
        let meta_path = dir.path().join("chunks.meta");

        // 256 MiB device — comfortably larger than the 16 MiB fragment
        // plus superblock + bitmap overhead.
        let store = PersistentChunkStore::init(&dev_path, &meta_path, 256 * 1024 * 1024).unwrap();

        // 16 MiB fragment — what EC-4+2 produces for a 64 MiB chunk
        // (the gateway's MAX_PLAINTEXT_PER_CHUNK).
        let frag_bytes: Vec<u8> = (0..16usize * 1024 * 1024)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        let chunk_id = ChunkId([0xEC; 32]);

        store
            .write_fragment(1, part(chunk_id, frag_bytes.clone()), "p")
            .expect("16 MiB EC fragment must fit in a single allocator call");

        let read_back = store
            .read_fragment(&chunk_id, 1, None)
            .expect("read_fragment after write_fragment must succeed")
            .ciphertext;
        assert_eq!(
            read_back.len(),
            frag_bytes.len(),
            "fragment length mismatch after round-trip",
        );
        assert_eq!(
            read_back, frag_bytes,
            "fragment bytes corrupted after round-trip",
        );
    }

    /// GH #39 follow-up: `PersistentChunkStore::from_device` must
    /// accept a pre-opened `Arc<dyn DeviceBackend>` so the runtime
    /// can inject `UringFileBackedDevice` (or any other backend the
    /// selector resolves) without `kiseki-chunk` knowing the concrete
    /// type. The existing `init`/`open` constructors hard-code
    /// `FileBackedDevice` inside `kiseki-chunk`, defeating the whole
    /// point of the `DeviceBackend` trait abstraction.
    ///
    /// Pin the contract: a chunk written into a store built from an
    /// injected device must round-trip through `read_chunk` on the
    /// same store, exercising the full write+read+meta path on the
    /// injected backend (no `FileBackedDevice` shortcut anywhere).
    #[test]
    fn from_device_round_trips_a_chunk() {
        use kiseki_block::file::FileBackedDevice;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let dev_path = dir.path().join("chunks.dev");
        let meta_path = dir.path().join("chunks.meta");

        // Open the device OUTSIDE the chunk store — this is the
        // injection point the runtime selector lives at. Once
        // KISEKI_IO_URING wiring lands, the runtime swaps
        // `FileBackedDevice` here for `UringFileBackedDevice`.
        let device: Arc<dyn DeviceBackend> =
            Arc::new(FileBackedDevice::init(&dev_path, 64 * 1024 * 1024).unwrap());

        let store = PersistentChunkStore::from_device(Arc::clone(&device), &meta_path)
            .expect("from_device init");

        let env = test_envelope(0x39);
        let chunk_id = env.chunk_id;
        let new_written = store.write_chunk(env, "default").unwrap();
        assert!(new_written, "first write must be new (not dedup)");

        let read_back = store.read_chunk(&chunk_id).unwrap();
        assert_eq!(read_back.ciphertext, vec![0x39u8; 256]);
        assert_eq!(read_back.chunk_id, chunk_id);

        // Same device handle is observable from the store — proves
        // the injection actually went through to the data plane.
        let handle = store.device_handle();
        assert!(
            Arc::ptr_eq(&handle, &device),
            "device_handle must be the same Arc the runtime injected; \
             from_device should not re-wrap or clone-construct internally",
        );
    }

    /// GH #39 runtime-toggle smoke test. The runtime resolves the
    /// device through [`kiseki_block::open_or_init_device`] (which
    /// honors `KISEKI_IO_URING`) and hands the resulting handle to
    /// [`PersistentChunkStore::from_device`]. This test exercises
    /// the same two-call sequence the runtime uses, proving the
    /// selector → constructor contract end-to-end without needing
    /// the `io_uring` kernel feature on CI (the selector falls back
    /// to `FileBackedDevice` when the Cargo feature isn't compiled
    /// in, which is exactly what we want under default Tier-1).
    ///
    /// We do NOT set `KISEKI_IO_URING` here because env vars are
    /// process-global and the parallel test runner would race other
    /// tests. The contract this pins is "selector returns a valid
    /// `Arc<dyn DeviceBackend>` and `from_device` round-trips a
    /// chunk through it"; the env-var branch of the selector is
    /// covered by the `kiseki-block` cross-backend layout tests.
    #[test]
    fn open_or_init_device_into_from_device_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let dev_path = dir.path().join("chunks.dev");
        let meta_path = dir.path().join("chunks.meta");

        // Same call sequence the runtime uses post-#39 wiring.
        let device =
            kiseki_block::open_or_init_device(&dev_path, 64 * 1024 * 1024).expect("selector init");
        let store =
            PersistentChunkStore::from_device(device, &meta_path).expect("from_device init");

        store
            .write_chunk(test_envelope(0x42), "default")
            .expect("write");
        let read_back = store.read_chunk(&ChunkId([0x42; 32])).expect("read");
        assert_eq!(
            read_back.ciphertext,
            vec![0x42u8; 256],
            "round-trip via selector + from_device must preserve payload",
        );
    }

    /// GH #137 — concurrency correctness for the parallelized write
    /// path. `write_chunk` now releases the `chunks` index lock across
    /// the device I/O, so N threads writing M distinct chunks each
    /// must all land. The store sits behind an `Arc` and every thread
    /// shares `&self` (no exclusive lock), exercising the parallel
    /// alloc + insert path. Every chunk must be readable afterwards
    /// with refcount 1, and the store must hold exactly N*M chunks.
    #[test]
    fn concurrent_distinct_chunk_writes_all_persist() {
        use std::sync::Arc;

        const THREADS: u32 = 16;
        const PER_THREAD: u32 = 32;

        let dir = tempfile::tempdir().unwrap();
        let dev_path = dir.path().join("chunks.dev");
        let meta_path = dir.path().join("chunks.meta");

        // Group-commit mode (sync_per_write=false) is the production
        // perf config; exercise the lock-release path under it.
        let store =
            Arc::new(PersistentChunkStore::init(&dev_path, &meta_path, 256 * 1024 * 1024).unwrap());
        store.set_sync_per_write(false);

        // Distinct chunk_id per (thread, index): first 4 bytes encode
        // the thread, next 4 encode the index. Distinct content too.
        let envelope_for = |t: u32, i: u32| {
            let mut id = [0u8; 32];
            id[0..4].copy_from_slice(&t.to_le_bytes());
            id[4..8].copy_from_slice(&i.to_le_bytes());
            Envelope {
                ciphertext: vec![
                    u8::try_from((t.wrapping_mul(31).wrapping_add(i)) % 256).unwrap();
                    128
                ],
                auth_tag: [0xAA; 16],
                nonce: [0xBB; 12],
                system_epoch: KeyEpoch(1),
                tenant_epoch: None,
                tenant_wrapped_material: None,
                chunk_id: ChunkId(id),
            }
        };

        let mut handles = Vec::new();
        for t in 0..THREADS {
            let store = Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                for i in 0..PER_THREAD {
                    let new = store
                        .write_chunk(envelope_for(t, i), "default")
                        .expect("concurrent write must succeed");
                    assert!(new, "distinct chunk must be a new write");
                }
            }));
        }
        for h in handles {
            h.join().expect("writer thread joined");
        }

        // Every distinct chunk readable with the right bytes + refcount.
        for t in 0..THREADS {
            for i in 0..PER_THREAD {
                let env = envelope_for(t, i);
                let read = store
                    .read_chunk(&env.chunk_id)
                    .expect("every chunk readable after concurrent writes");
                assert_eq!(read.ciphertext, env.ciphertext, "chunk content preserved");
                assert_eq!(
                    store.refcount(&env.chunk_id).unwrap(),
                    1,
                    "distinct chunk refcount must be exactly 1",
                );
            }
        }

        let stats = store.storage_stats();
        assert_eq!(
            stats.chunk_count,
            u64::from(THREADS * PER_THREAD),
            "store must hold exactly N*M distinct chunks",
        );
    }

    /// GH #137 — dedup correctness under concurrency. N threads write
    /// the SAME content (same `chunk_id`) at once. The lock-release +
    /// re-check race handling in `write_chunk` must collapse them to a
    /// single stored chunk with refcount == N: exactly one thread sees
    /// `Ok(true)` (the real write), the rest see `Ok(false)` (dedup or
    /// lost-race). No lost updates, no double-free, no panic/deadlock.
    /// The lost-race losers leave orphan extents reclaimed by the
    /// scrub — never charged to the refcount.
    #[test]
    fn concurrent_same_chunk_writes_dedup_refcount() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;

        const THREADS: u32 = 16;

        let dir = tempfile::tempdir().unwrap();
        let dev_path = dir.path().join("chunks.dev");
        let meta_path = dir.path().join("chunks.meta");

        let store =
            Arc::new(PersistentChunkStore::init(&dev_path, &meta_path, 256 * 1024 * 1024).unwrap());
        store.set_sync_per_write(false);

        let new_writes = Arc::new(AtomicU32::new(0));
        let chunk_id = ChunkId([0x7C; 32]);

        let mut handles = Vec::new();
        for _ in 0..THREADS {
            let store = Arc::clone(&store);
            let new_writes = Arc::clone(&new_writes);
            handles.push(std::thread::spawn(move || {
                let env = Envelope {
                    ciphertext: vec![0x7C; 4096],
                    auth_tag: [0xAA; 16],
                    nonce: [0xBB; 12],
                    system_epoch: KeyEpoch(1),
                    tenant_epoch: None,
                    tenant_wrapped_material: None,
                    chunk_id,
                };
                if store.write_chunk(env, "default").expect("write ok") {
                    new_writes.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        for h in handles {
            h.join().expect("writer thread joined");
        }

        // Exactly one thread performed the real write; the rest were
        // dedup hits (either the fast path or the post-I/O re-check).
        assert_eq!(
            new_writes.load(Ordering::SeqCst),
            1,
            "exactly one concurrent writer of identical content must be the new write",
        );
        // Final refcount accounts for every writer — no lost updates.
        assert_eq!(
            store.refcount(&chunk_id).unwrap(),
            u64::from(THREADS),
            "refcount must equal the number of concurrent writers",
        );
        // Exactly one chunk stored, readable with the right bytes.
        let stats = store.storage_stats();
        assert_eq!(
            stats.chunk_count, 1,
            "identical content dedups to one chunk"
        );
        let read = store.read_chunk(&chunk_id).unwrap();
        assert_eq!(read.ciphertext, vec![0x7C; 4096], "deduped chunk readable");
    }

    /// GH #137 — the in-memory `ChunkStore` behind a shared
    /// `SyncBridge` must also tolerate concurrent `&self` writers
    /// without deadlock or lost updates, even though it stays
    /// effectively serial (one mutex per map). std threads share an
    /// `Arc<SyncBridge<ChunkStore>>` and drive the async write inline.
    #[test]
    fn concurrent_chunkstore_writes_through_shared_sync_bridge() {
        use crate::async_ops::SyncBridge;
        use crate::store::ChunkStore;
        use std::sync::Arc;

        const THREADS: u32 = 16;
        const PER_THREAD: u32 = 16;

        let store = ChunkStore::new();
        store.add_pool(crate::pool::AffinityPool::new(
            "default",
            crate::pool::DurabilityStrategy::Replication { copies: 1 },
            1 << 30,
        ));
        let bridge = Arc::new(SyncBridge::new(store));

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .build()
            .unwrap();

        let envelope_for = |t: u32, i: u32| {
            let mut id = [0u8; 32];
            id[0..4].copy_from_slice(&t.to_le_bytes());
            id[4..8].copy_from_slice(&i.to_le_bytes());
            Envelope {
                ciphertext: vec![0xCD; 64],
                auth_tag: [0u8; 16],
                nonce: [0u8; 12],
                system_epoch: KeyEpoch(1),
                tenant_epoch: None,
                tenant_wrapped_material: None,
                chunk_id: ChunkId(id),
            }
        };

        rt.block_on(async {
            use crate::async_ops::AsyncChunkOps;
            let mut tasks = Vec::new();
            for t in 0..THREADS {
                let bridge = Arc::clone(&bridge);
                tasks.push(tokio::spawn(async move {
                    for i in 0..PER_THREAD {
                        let new = bridge
                            .write_chunk(envelope_for(t, i), "default")
                            .await
                            .expect("write ok");
                        assert!(new, "distinct chunk is a new write");
                    }
                }));
            }
            for task in tasks {
                task.await.expect("task joined");
            }

            // All N*M distinct chunks readable with refcount 1.
            for t in 0..THREADS {
                for i in 0..PER_THREAD {
                    let env = envelope_for(t, i);
                    assert_eq!(bridge.refcount(&env.chunk_id).await.unwrap(), 1);
                }
            }
        });
    }
}
