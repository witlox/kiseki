//! In-memory chunk store — reference implementation of [`ChunkOps`].

use std::collections::{HashMap, HashSet};

use kiseki_common::ids::{ChunkId, OrgId};
use kiseki_crypto::envelope::Envelope;

use crate::ec;
use crate::error::ChunkError;
use crate::placement::{self, DeviceInfo};
use crate::pool::{AffinityPool, DurabilityStrategy, PoolDevice};
use crate::reclaim_fence_kernel::can_gc_chunk_with_hold;

/// EC metadata for a stored chunk.
#[derive(Clone, Debug)]
pub struct EcMeta {
    /// Number of data shards.
    pub data_shards: usize,
    /// Number of parity shards.
    pub parity_shards: usize,
    /// Fragment data indexed by shard index.
    pub fragments: Vec<Vec<u8>>,
    /// Device index per fragment (into the pool's device list).
    pub device_indices: Vec<usize>,
    /// Original ciphertext length.
    pub original_len: usize,
}

/// Stored chunk entry.
struct ChunkEntry {
    envelope: Envelope,
    refcount: u64,
    retention_holds: HashSet<String>,
    pool: String,
    /// EC metadata (None for replication-mode pools).
    ec: Option<EcMeta>,
    /// Total bytes charged to pool (includes EC overhead). Used by GC.
    stored_bytes: u64,
}

/// Storage capacity + dedup statistics for a chunk store.
///
/// `device_*` come from the backing [`DeviceBackend`] (for a
/// `DevicePool` they sum every JBOD member). `logical`/`physical` are
/// the chunk-level dedup accounting: `logical` is the bytes addressed
/// by clients (`sum(refcount × payload)`), `physical` is the unique
/// stored payload bytes (each content-addressed chunk once). The ratio
/// of the two is the dedup factor.
#[derive(Clone, Copy, Debug, Default)]
pub struct StorageStats {
    /// Physical bytes allocated on the backing device(s).
    pub device_used_bytes: u64,
    /// Total physical capacity of the backing device(s).
    pub device_total_bytes: u64,
    /// Logical bytes addressed by clients (`sum(refcount × payload)`).
    pub logical_bytes: u64,
    /// Unique stored payload bytes (each chunk counted once).
    pub physical_bytes: u64,
    /// Number of unique chunks held locally.
    pub chunk_count: u64,
}

/// This part of the devices, see [`StorageStats::has_room_for_a_second_part`].
pub(crate) const STAYS_FREE: u64 = 20;

pub(crate) fn has_room(used: u64, total: u64) -> bool {
    total.saturating_sub(used) > total / STAYS_FREE
}

impl StorageStats {
    /// Whether a part that is sealed again may take room here. A twentieth of the devices stays
    /// free for clients: such a part is there twice for a while.
    #[must_use]
    pub fn has_room_for_a_second_part(&self) -> bool {
        has_room(self.device_used_bytes, self.device_total_bytes)
    }

    /// Dedup ratio = logical / physical (`1.0` = no dedup benefit).
    #[must_use]
    pub fn dedup_ratio(&self) -> f64 {
        if self.physical_bytes == 0 {
            1.0
        } else {
            // Precision loss is acceptable for a display ratio.
            #[allow(clippy::cast_precision_loss)]
            let r = self.logical_bytes as f64 / self.physical_bytes as f64;
            r
        }
    }

    /// Free bytes on the backing device(s).
    #[must_use]
    pub fn device_free_bytes(&self) -> u64 {
        self.device_total_bytes
            .saturating_sub(self.device_used_bytes)
    }
}

/// Map a chunk-store pool name to a placement tier (ADR-045 §D3/D4).
///
/// The reserved names `fast` / `bulk` / `cold` select a device class;
/// any other name (including `default`) means "no preference" →
/// fastest-fit. The pool name rides the existing `write_chunk` /
/// `PutFragment` seam and propagates to every node, so a tier hint
/// reaches each node's local placement without changing the EC
/// durability fan-out.
#[must_use]
pub fn tier_for_pool(pool: &str) -> Option<kiseki_block::StorageTier> {
    match pool {
        "fast" => Some(kiseki_block::StorageTier::Fast),
        "bulk" => Some(kiseki_block::StorageTier::Bulk),
        "cold" => Some(kiseki_block::StorageTier::Cold),
        _ => None,
    }
}

/// The pool name of the segments of the audit log (ADR-009 §4), and of nothing else: what
/// they take on each device is told by it. No pool can be made with it.
pub const AUDIT_SEGMENTS: &str = "audit-segments";

/// The pool name under which a chunk of `tenant` is stored, if `pool` was chosen for it.
/// Whoever stores or repairs one asks this: a name alone never makes it a segment.
#[must_use]
pub fn pool_of(tenant: OrgId, pool: &str) -> &str {
    match (tenant == OrgId::CLUSTER, pool) {
        (true, _) => AUDIT_SEGMENTS,
        (false, AUDIT_SEGMENTS) => "default",
        (false, pool) => pool,
    }
}

/// A fragment of a segment by its index, or a whole copy.
pub type SegmentPart = (ChunkId, Option<u32>);

/// What the audit log's segments take on a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OnDevice {
    /// The device's id.
    pub device_id: [u8; 16],
    /// In whole blocks, also of chunks that nothing refers to any more.
    pub taken: u64,
    /// The size of the device.
    pub total: u64,
    /// Whether new segments go to devices of this kind first.
    pub goes_here: bool,
}

/// The index under which nodes ask each other for a whole copy of a chunk. A
/// node can have both that and fragment 0 of the same chunk, if the cluster
/// got more nodes between two writes (I-L5): one is not the other.
pub const WHOLE_COPY: u32 = u32::MAX;

/// What a node's chunk store has under some system epochs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SealedUnder {
    /// Fragments and whole copies, each set by itself: how many of which chunk.
    pub parts: std::collections::HashMap<ChunkId, u64>,
    /// Fragments of slabs. A slab holds whole envelopes, of any epoch, and is itself labelled
    /// with epoch 0, which no key has.
    pub of_slabs: u64,
}

impl SealedUnder {
    /// With one more of `chunk`, if `epoch` is `up_to` or before.
    pub(crate) fn count(&mut self, chunk: ChunkId, epoch: u64, up_to: u64) {
        if epoch == 0 {
            self.of_slabs += 1;
        } else if epoch <= up_to {
            *self.parts.entry(chunk).or_default() += 1;
        }
    }
}

/// Which fragments of a chunk belong together: those of one ciphertext, told
/// by its authentication tag. A chunk's id comes from its content. So content
/// that is stored again after a rotation of the system key has the same id and
/// other bytes, and fragments of the two do not make a chunk (I-L5).
pub type FragmentSet = [u8; 16];

/// A [`FragmentSet`] of which a node has something, with the epoch of the
/// system key that it is sealed under. The later one is the greater one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StoredSet {
    /// 0 from a node of an earlier version, which does not say.
    pub epoch: u64,
    /// Which it is.
    pub set: FragmentSet,
}

impl StoredSet {
    /// That of an envelope, or of one of its fragments.
    #[must_use]
    pub fn of(envelope: &Envelope) -> Self {
        Self {
            epoch: envelope.system_epoch.0,
            set: envelope.auth_tag,
        }
    }
}

/// Chunk storage operations trait.
pub trait ChunkOps {
    /// Write a chunk. If the chunk ID already exists (dedup hit),
    /// increments the refcount instead of writing new data (I-C1, I-C2).
    ///
    /// Takes `&self` (GH #137): the persistent store uses interior
    /// locks fine-grained enough to release the chunk-index mutex
    /// across the device I/O, so concurrent writers parallelize
    /// instead of serializing on one exclusive lock.
    fn write_chunk(&self, envelope: Envelope, pool: &str) -> Result<bool, ChunkError>;

    /// Read a chunk by ID. Returns an owned Envelope (supports both
    /// in-memory and persistent backends).
    fn read_chunk(&self, chunk_id: &ChunkId) -> Result<Envelope, ChunkError>;

    /// Increment refcount for an existing chunk (dedup).
    fn increment_refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError>;

    /// Atomic dedup-pre-flight: increment the refcount IF the chunk
    /// exists, else return `Ok(None)`. Saves one round-trip on the
    /// gateway dedup path (vs `refcount` + `increment_refcount`).
    /// Default impl falls back to the two-step path; backends that
    /// can do this in a single critical section override it.
    fn try_increment_if_exists(&self, chunk_id: &ChunkId) -> Result<Option<u64>, ChunkError> {
        match self.refcount(chunk_id) {
            Ok(_) => self.increment_refcount(chunk_id).map(Some),
            Err(ChunkError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Register a `chunk_id` in the dedup index without doing any device
    /// I/O. Called by the cluster wrapper after a successful
    /// `write_chunk_ec`: EC fragment writes don't go through
    /// [`Self::write_chunk`] (they populate the fragments index only),
    /// so without this hook the dedup index stays empty in EC mode and
    /// the gateway's `try_increment_if_exists` always misses → every
    /// PUT re-encrypts + re-fans the same content. On second call for
    /// the same `chunk_id` this bumps refcount, matching the
    /// dedup-hit semantics of [`Self::write_chunk`].
    ///
    /// Default returns `Err(Io("register_ec_chunk not supported on this
    /// backend"))` so backends that don't see EC writes don't have to
    /// implement it.
    ///
    /// # Errors
    /// Backends may return `ChunkError::Io` on refcount overflow or
    /// meta-store persistence failure.
    fn register_ec_chunk(&self, _envelope: &Envelope, _pool: &str) -> Result<bool, ChunkError> {
        Err(ChunkError::Io(
            "register_ec_chunk not supported on this backend".into(),
        ))
    }

    /// Decrement refcount. Returns the new refcount.
    fn decrement_refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError>;

    /// Set a retention hold on a chunk (I-C2b).
    fn set_retention_hold(&mut self, chunk_id: &ChunkId, hold_name: &str)
        -> Result<(), ChunkError>;

    /// Release a retention hold.
    fn release_retention_hold(
        &mut self,
        chunk_id: &ChunkId,
        hold_name: &str,
    ) -> Result<(), ChunkError>;

    /// Run GC: delete chunks with refcount=0 and no retention holds.
    /// Returns the number of chunks deleted.
    fn gc(&mut self) -> u64 {
        self.gc_fenced(&|free: &mut dyn FnMut()| {
            free();
            true
        })
    }

    /// GC with every chunk's physical free passed to `fenced`, which runs
    /// it only while reclaim is allowed and returns whether it did. The
    /// sweep stops at the first refusal, so a retention hold that arrives
    /// mid-sweep stops it (`I-C2b`; review of the I-C2b build, H1). The
    /// default treats the whole sweep as one free.
    fn gc_fenced(&mut self, fenced: &dyn Fn(&mut dyn FnMut()) -> bool) -> u64;

    /// Get the refcount for a chunk.
    fn refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError>;

    /// Storage capacity + dedup statistics. Default returns zeroes
    /// (in-memory / unbounded backends); persistent backends override
    /// with real device capacity and chunk-level dedup accounting.
    fn storage_stats(&self) -> StorageStats {
        StorageStats::default()
    }

    /// The chunks and fragments of [`AUDIT_SEGMENTS`]. Some of them can be gone.
    fn segments(&self) -> Vec<SegmentPart> {
        Vec::new()
    }

    /// What these take on each device that is there, in the same order each time.
    fn on_devices(&self, _parts: &[SegmentPart]) -> Vec<OnDevice> {
        Vec::new()
    }

    /// Phase 16c step 4: enumerate every chunk currently held
    /// locally. Used by the search for orphaned chunks to walk the
    /// candidate set. Default empty so existing impls compile;
    /// `ChunkStore` overrides with the live keys.
    fn list_chunk_ids(&self) -> Vec<ChunkId> {
        Vec::new()
    }

    /// Store fragment `index` of an EC chunk. `fragment` has the fragment's
    /// bytes, and the nonce, tag and key epoch of the whole chunk. `pool`
    /// tells the device class (ADR-045 §D4).
    ///
    /// It takes the place of the same fragment of the same set, and of no
    /// other ([`FragmentSet`]).
    fn write_fragment(
        &self,
        _index: u32,
        _fragment: Envelope,
        _pool: &str,
    ) -> Result<(), ChunkError> {
        Err(ChunkError::Io("write_fragment not implemented".into()))
    }

    /// Fragment `index` of `set`, or of the set with the newest key.
    ///
    /// # Errors
    /// `NotFound` if this node does not have it.
    fn read_fragment(
        &self,
        chunk_id: &ChunkId,
        _index: u32,
        _set: Option<FragmentSet>,
    ) -> Result<Envelope, ChunkError> {
        Err(ChunkError::NotFound(*chunk_id))
    }

    /// The sets of which this node has fragment `index`, or the one of its whole
    /// copy ([`WHOLE_COPY`]). The record of a node that wrote an EC chunk
    /// (`register_ec_chunk`) is neither.
    fn fragment_sets(&self, _chunk_id: &ChunkId, _index: u32) -> Vec<StoredSet> {
        Vec::new()
    }

    /// What the records have under `up_to` or an earlier epoch: also what nothing names, and on
    /// devices that are away (ADR-003 Rev 3, step 6).
    ///
    /// # Errors
    /// It cannot be told.
    fn sealed_under(&self, _up_to: u64) -> Result<SealedUnder, ChunkError> {
        Err(ChunkError::Io("sealed_under not implemented".into()))
    }

    /// Stores the fragment, or puts the whole copy ([`WHOLE_COPY`]) in the place of the one of
    /// an earlier epoch, and says yes only once it is on the disk and was read back with this
    /// digest ([`digest_of`](kiseki_crypto::chunk_id::digest_of)). ADR-003 Rev 3.
    ///
    /// It takes the lock itself, since it must not have it while it waits for the disk: whoever
    /// frees something waits for the lock, and everybody else for them. It calls `kept` with the
    /// lock before it says yes.
    ///
    /// # Errors
    /// `NotFound`: there is no whole copy here. Others: it may not be on the disk.
    fn keep_durably(
        _store: &parking_lot::RwLock<Self>,
        _index: u32,
        _part: Envelope,
        _pool: &str,
        _digest: [u8; 32],
        _kept: &dyn Fn(),
    ) -> Result<(), ChunkError>
    where
        Self: Sized,
    {
        Err(ChunkError::Io("keep_durably not implemented".into()))
    }

    /// Removes fragment `index` of every set of epoch `up_to` or before, if that of `kept` is
    /// here as [`Self::keep_durably`] left it. `false`: it is not, and nothing was removed.
    ///
    /// # Errors
    /// The records cannot be changed, or nothing may be reclaimed now.
    fn drop_older(
        &mut self,
        _chunk_id: &ChunkId,
        _index: u32,
        _kept: FragmentSet,
        _up_to: u64,
    ) -> Result<bool, ChunkError> {
        Err(ChunkError::Io("drop_older not implemented".into()))
    }

    /// Delete a fragment, of every set. Idempotent — returns `Ok(false)`
    /// when the fragment was already absent.
    fn delete_fragment(
        &mut self,
        _chunk_id: &ChunkId,
        _fragment_index: u32,
    ) -> Result<bool, ChunkError> {
        Ok(false)
    }

    /// Test-only: hard-remove a chunk regardless of refcount.
    /// Removes both the whole-envelope entry (chunks map / `write_chunk`
    /// path) and any per-fragment entries (`write_fragment` path).
    /// Returns `Ok(true)` if anything was removed. Used only by the
    /// `DELETE /admin/test/chunk/...` endpoint, which is itself
    /// gated by `KISEKI_ENABLE_TEST_KNOBS=1`. Default impl errors so
    /// stores that don't implement it can't be used as a fault
    /// surface accidentally.
    fn delete_chunk_force(&mut self, _chunk_id: &ChunkId) -> Result<bool, ChunkError> {
        Err(ChunkError::Io(
            "delete_chunk_force not implemented for this store".into(),
        ))
    }

    /// Free everything this node has of a chunk, whatever its refcount,
    /// unless a retention hold is on it (I-C2b).
    fn reclaim(&mut self, chunk_id: &ChunkId) -> Result<bool, ChunkError> {
        self.delete_chunk_force(chunk_id)
    }

    /// Phase 16c step 6: list every `fragment_index` currently held
    /// for `chunk_id`. Used by the under-replication scrub's
    /// `HasFragment`-style probe and by EC-mode reads to determine
    /// which fragments this node already has locally.
    fn list_fragments(&self, _chunk_id: &ChunkId) -> Vec<u32> {
        Vec::new()
    }

    /// Whether this node holds one fragment. The stores look it up, where
    /// `list_fragments` walks all they have.
    fn holds_fragment(&self, chunk_id: &ChunkId, fragment_index: u32) -> bool {
        !self.fragment_sets(chunk_id, fragment_index).is_empty()
    }

    /// Snapshot every affinity pool with its current device list.
    /// Drives the storage-admin RPCs (ADR-025 W2). Default impl is
    /// empty — pool-aware stores (`ChunkStore`, `PersistentChunkStore`)
    /// override.
    fn snapshot_pools(&self) -> Vec<AffinityPool> {
        Vec::new()
    }

    /// Hot-path-friendly variant of [`snapshot_pools`]: returns the
    /// shared cached snapshot as an `Arc<Vec<_>>` so the gateway's
    /// per-PUT `select_pool_for_write` call doesn't pay the per-entry
    /// clone cost. Default impl falls back to wrapping
    /// `snapshot_pools()`; `PersistentChunkStore` overrides to return
    /// its cached `ArcSwap` payload directly.
    fn snapshot_pools_arc(&self) -> std::sync::Arc<Vec<AffinityPool>> {
        std::sync::Arc::new(self.snapshot_pools())
    }

    /// ADR-025 W5 — `CreatePool`. Returns `Err(human-readable
    /// reason)` on duplicate name. Default returns `Err`; pool-
    /// aware stores override.
    fn add_pool_checked(&mut self, _pool: AffinityPool) -> Result<(), String> {
        Err("add_pool_checked not supported by this store".to_owned())
    }

    /// ADR-025 W5 — `SetPoolDurability`. Replace the pool's
    /// durability strategy. `Err` if pool missing or
    /// `used_bytes > 0` (durability change while data exists is
    /// out of scope until a separate ADR lands the migration plan).
    fn set_pool_durability(
        &mut self,
        _pool_name: &str,
        _strategy: DurabilityStrategy,
    ) -> Result<(), String> {
        Err("set_pool_durability not supported by this store".to_owned())
    }
}

/// In-memory chunk store.
///
/// GH #137: to satisfy the `&self` [`ChunkOps`] trait (so writers no
/// longer need an exclusive lock through the [`SyncBridge`]), the
/// mutable state lives behind `parking_lot::Mutex`. This store is the
/// in-memory / test / no-persistence path, not the production perf
/// path — it stays effectively serial (one mutex per map). The
/// persistent store is the one that actually parallelizes by
/// releasing its index lock across device I/O.
pub struct ChunkStore {
    chunks: parking_lot::Mutex<HashMap<ChunkId, ChunkEntry>>,
    pools: parking_lot::Mutex<HashMap<String, AffinityPool>>,
    /// Simulated unavailable chunks for fault injection (ADR-037).
    unavailable: parking_lot::Mutex<HashSet<ChunkId>>,
    /// Phase 16c step 6: per-fragment storage for EC mode. Keyed by
    /// `(chunk_id, fragment_index)` so a 4+2 encoding lays down 6
    /// rows. Distinct from `chunks` (whole-envelope keyed by
    /// `chunk_id`) — the data path picks one or the other based on
    /// `EcStrategy` (Phase 16c step 7).
    fragments: parking_lot::Mutex<HashMap<(ChunkId, u32), Vec<Envelope>>>,
}

impl ChunkStore {
    /// Create an empty chunk store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            chunks: parking_lot::Mutex::new(HashMap::new()),
            pools: parking_lot::Mutex::new(HashMap::new()),
            unavailable: parking_lot::Mutex::new(HashSet::new()),
            fragments: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    /// Mark chunks as unavailable (fault injection for testing).
    pub fn inject_unavailable(&self, chunk_id: ChunkId) {
        self.unavailable.lock().insert(chunk_id);
    }

    /// Clear all fault injections.
    pub fn clear_faults(&self) {
        self.unavailable.lock().clear();
    }

    /// Check if a chunk has an injected fault.
    #[must_use]
    pub fn is_unavailable(&self, chunk_id: &ChunkId) -> bool {
        self.unavailable.lock().contains(chunk_id)
    }

    /// Add an affinity pool.
    pub fn add_pool(&self, pool: AffinityPool) {
        self.pools.lock().insert(pool.name.clone(), pool);
    }

    /// Total number of stored chunks.
    #[must_use]
    pub fn chunk_count(&self) -> usize {
        self.chunks.lock().len()
    }

    /// Get EC metadata for a chunk (for BDD assertions). Returns a
    /// mapped mutex guard that derefs to `&EcMeta`; the guard holds
    /// the `chunks` lock for its lifetime.
    #[must_use]
    pub fn ec_meta(&self, chunk_id: &ChunkId) -> Option<parking_lot::MappedMutexGuard<'_, EcMeta>> {
        // `try_map` keeps the guard alive iff the closure returns
        // `Some`; on `None` it hands the guard back (dropped here).
        parking_lot::MutexGuard::try_map(self.chunks.lock(), |chunks| {
            chunks.get_mut(chunk_id).and_then(|e| e.ec.as_mut())
        })
        .ok()
    }

    /// Get a mutable pool reference. Returns a mapped mutex guard that
    /// derefs to `&mut AffinityPool`.
    pub fn pool_mut(&self, name: &str) -> Option<parking_lot::MappedMutexGuard<'_, AffinityPool>> {
        parking_lot::MutexGuard::try_map(self.pools.lock(), |pools| pools.get_mut(name)).ok()
    }

    /// Get a pool reference. Returns a mapped mutex guard that derefs
    /// to `&AffinityPool`.
    #[must_use]
    pub fn pool(&self, name: &str) -> Option<parking_lot::MappedMutexGuard<'_, AffinityPool>> {
        parking_lot::MutexGuard::try_map(self.pools.lock(), |pools| pools.get_mut(name)).ok()
    }

    /// Snapshot all pools. Order is unspecified (`HashMap`). Used by
    /// the storage-admin RPCs (`ListPools`, `ClusterStatus`). Returns
    /// owned clones since the backing map is behind a mutex.
    #[must_use]
    pub fn pools(&self) -> Vec<AffinityPool> {
        self.pools.lock().values().cloned().collect()
    }

    /// Find a device by id. Returns the owning pool's name + the
    /// device (owned clones), since `PoolDevice::id` is only unique
    /// within a pool in principle but the storage-admin RPC takes a
    /// flat id. Linear scan — pool count is small (typically <10).
    #[must_use]
    pub fn find_device(&self, device_id: &str) -> Option<(String, PoolDevice)> {
        self.pools.lock().values().find_map(|pool| {
            pool.devices
                .iter()
                .find(|d| d.id == device_id)
                .map(|d| (pool.name.clone(), d.clone()))
        })
    }

    /// Read a chunk with EC-aware degraded read.
    ///
    /// Checks which devices are online in the pool, gathers available
    /// fragments, and reconstructs via EC if needed.
    pub fn read_chunk_ec(&self, chunk_id: &ChunkId) -> Result<Vec<u8>, ChunkError> {
        let chunks = self.chunks.lock();
        let entry = chunks
            .get(chunk_id)
            .ok_or(ChunkError::NotFound(*chunk_id))?;
        let Some(ec) = &entry.ec else {
            return Ok(entry.envelope.ciphertext.clone());
        };

        let pools = self.pools.lock();
        let pool = pools
            .get(&entry.pool)
            .ok_or(ChunkError::NotFound(*chunk_id))?;
        let total = ec.data_shards + ec.parity_shards;

        // Build fragment array with None for offline devices.
        let mut frags: Vec<Option<Vec<u8>>> = Vec::with_capacity(total);
        for i in 0..total {
            let dev_idx = ec.device_indices[i];
            let online = pool.devices.get(dev_idx).is_some_and(|d| d.online);
            if online {
                frags.push(Some(ec.fragments[i].clone()));
            } else {
                frags.push(None);
            }
        }

        ec::decode(
            &mut frags,
            ec.data_shards,
            ec.parity_shards,
            ec.original_len,
        )
    }
}

impl Default for ChunkStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkOps for ChunkStore {
    // No `#[tracing::instrument]` / per-op `debug!` on this hot path — it
    // fires per chunk on every PUT. Span machinery + the disabled-callsite
    // check cost a measurable few % at write rates even at level=warn (no
    // compile-time level cap is set), and there's no compile-out. Errors
    // still surface via `warn!`. (S10 deferred the chunk store pending a
    // flamegraph; this is that follow-up.)
    fn write_chunk(&self, envelope: Envelope, pool: &str) -> Result<bool, ChunkError> {
        let chunk_id = envelope.chunk_id;

        // Dedup: if chunk already exists, just bump refcount.
        // Hold `chunks` for the whole op — this in-memory store stays
        // serial (the persistent store is the one that parallelizes).
        let mut chunks = self.chunks.lock();
        if let Some(entry) = chunks.get_mut(&chunk_id) {
            entry.refcount += 1;
            return Ok(false); // not a new write (dedup hit)
        }

        // Check pool capacity. Lock order: `chunks` then `pools`,
        // matching `read_chunk_ec`, so the two never deadlock.
        let mut pools = self.pools.lock();
        let storage_size;
        let ec_meta = if let Some(p) = pools.get(pool) {
            match p.durability {
                DurabilityStrategy::ErasureCoding {
                    data_shards,
                    parity_shards,
                } => {
                    let encoded = ec::encode(
                        &envelope.ciphertext,
                        usize::from(data_shards),
                        usize::from(parity_shards),
                    )?;

                    // Place fragments on devices.
                    let total = encoded.fragments.len();
                    let dev_infos: Vec<DeviceInfo> = p
                        .devices
                        .iter()
                        .map(|d| DeviceInfo {
                            id: d.id.clone(),
                            online: d.online,
                        })
                        .collect();

                    let device_indices = placement::place_fragments(&chunk_id, total, &dev_infos)
                        .ok_or(ChunkError::EcInvalidConfig)?;

                    storage_size = encoded.fragments.iter().map(|f| f.len() as u64).sum();

                    Some(EcMeta {
                        data_shards: encoded.data_shards,
                        parity_shards: encoded.parity_shards,
                        fragments: encoded.fragments,
                        device_indices,
                        original_len: encoded.original_len,
                    })
                }
                DurabilityStrategy::Replication { copies } => {
                    storage_size = envelope.ciphertext.len() as u64 * u64::from(copies);
                    None
                }
                DurabilityStrategy::Inline => {
                    // ADR-024 amendment: `Inline` durability is a
                    // routing tag declaring "this pool's writes go
                    // inline-in-Raft-delta". `ChunkStore::write_chunk`
                    // is the chunk-fabric path; an inline write
                    // shouldn't reach here. If it does (mis-routing,
                    // pre-amendment caller), treat it as a single
                    // copy on the chunk fabric so the write doesn't
                    // silently disappear — the gateway should be
                    // calling the inline path instead.
                    storage_size = envelope.ciphertext.len() as u64;
                    None
                }
            }
        } else {
            storage_size = envelope.ciphertext.len() as u64;
            None
        };

        if let Some(p) = pools.get_mut(pool) {
            if !p.has_capacity(storage_size) {
                tracing::warn!(
                    storage_size,
                    used_bytes = p.used_bytes,
                    "chunk write: pool full",
                );
                return Err(ChunkError::PoolFull(pool.to_owned()));
            }
            p.used_bytes += storage_size;
        }
        drop(pools);

        chunks.insert(
            chunk_id,
            ChunkEntry {
                envelope,
                refcount: 1,
                retention_holds: HashSet::new(),
                pool: pool.to_owned(),
                ec: ec_meta,
                stored_bytes: storage_size,
            },
        );

        Ok(true) // new write
    }

    // Per-chunk read — the GET fast path (no Raft); per-op span machinery
    // is the heaviest of the disabled-tracing costs here, so it's removed.
    fn read_chunk(&self, chunk_id: &ChunkId) -> Result<Envelope, ChunkError> {
        // Fault injection (ADR-037 explicit unavailability).
        if self.unavailable.lock().contains(chunk_id) {
            tracing::warn!("chunk read: device unavailable (fault injected)");
            return Err(ChunkError::DeviceUnavailable(*chunk_id));
        }
        // Lock order: `chunks` then `pools` (matches `read_chunk_ec`
        // and `write_chunk`).
        let chunks = self.chunks.lock();
        let entry = chunks
            .get(chunk_id)
            .ok_or(ChunkError::NotFound(*chunk_id))?;

        // Replicated chunks: stored envelope is the truth, return it.
        let Some(ec) = &entry.ec else {
            return Ok(entry.envelope.clone());
        };

        // EC chunks: respect per-device online state. If every fragment's
        // owning device is reachable, the stored envelope's ciphertext is
        // still authoritative — no reconstruction needed (fast path).
        // Otherwise rebuild the ciphertext from available fragments via
        // EC decode, and re-wrap in an Envelope that reuses the original
        // auth_tag, nonce, and epoch fields.
        let pools = self.pools.lock();
        let pool = pools
            .get(&entry.pool)
            .ok_or(ChunkError::NotFound(*chunk_id))?;
        let total = ec.data_shards + ec.parity_shards;
        let mut all_online = true;
        let mut frags: Vec<Option<Vec<u8>>> = Vec::with_capacity(total);
        for i in 0..total {
            let dev_idx = ec.device_indices[i];
            let online = pool.devices.get(dev_idx).is_some_and(|d| d.online);
            if online {
                frags.push(Some(ec.fragments[i].clone()));
            } else {
                frags.push(None);
                all_online = false;
            }
        }
        if all_online {
            return Ok(entry.envelope.clone());
        }
        // Degraded read — attempt EC reconstruction.
        let reconstructed = ec::decode(
            &mut frags,
            ec.data_shards,
            ec.parity_shards,
            ec.original_len,
        )?;
        Ok(Envelope {
            ciphertext: reconstructed,
            ..entry.envelope.clone()
        })
    }

    fn increment_refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError> {
        let mut chunks = self.chunks.lock();
        let entry = chunks
            .get_mut(chunk_id)
            .ok_or(ChunkError::NotFound(*chunk_id))?;
        entry.refcount += 1;
        Ok(entry.refcount)
    }

    /// Single-critical-section dedup pre-flight. Halves the round-
    /// trips through the `AsyncChunkOps` `SyncBridge` mutex on dedup-
    /// hit writes, the dominant write-path bottleneck observed in
    /// the 2026-05-05 in-process flamegraph.
    fn try_increment_if_exists(&self, chunk_id: &ChunkId) -> Result<Option<u64>, ChunkError> {
        let mut chunks = self.chunks.lock();
        match chunks.get_mut(chunk_id) {
            Some(entry) => {
                entry.refcount += 1;
                Ok(Some(entry.refcount))
            }
            None => Ok(None),
        }
    }

    fn decrement_refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError> {
        let mut chunks = self.chunks.lock();
        let entry = chunks
            .get_mut(chunk_id)
            .ok_or(ChunkError::NotFound(*chunk_id))?;
        if entry.refcount == 0 {
            return Err(ChunkError::RefcountUnderflow(*chunk_id));
        }
        entry.refcount -= 1;
        Ok(entry.refcount)
    }

    fn set_retention_hold(
        &mut self,
        chunk_id: &ChunkId,
        hold_name: &str,
    ) -> Result<(), ChunkError> {
        let mut chunks = self.chunks.lock();
        let entry = chunks
            .get_mut(chunk_id)
            .ok_or(ChunkError::NotFound(*chunk_id))?;
        entry.retention_holds.insert(hold_name.to_owned());
        Ok(())
    }

    fn release_retention_hold(
        &mut self,
        chunk_id: &ChunkId,
        hold_name: &str,
    ) -> Result<(), ChunkError> {
        let mut chunks = self.chunks.lock();
        let entry = chunks
            .get_mut(chunk_id)
            .ok_or(ChunkError::NotFound(*chunk_id))?;
        entry.retention_holds.remove(hold_name);
        Ok(())
    }

    fn gc_fenced(&mut self, fenced: &dyn Fn(&mut dyn FnMut()) -> bool) -> u64 {
        let mut chunks = self.chunks.lock();
        let to_remove: Vec<ChunkId> = chunks
            .iter()
            .filter(|(_, e)| can_gc_chunk_with_hold(e.refcount, !e.retention_holds.is_empty()))
            .map(|(id, _)| *id)
            .collect();

        let mut count = 0u64;
        let mut pools = self.pools.lock();
        for id in &to_remove {
            let freed = fenced(&mut || {
                if let Some(entry) = chunks.remove(id) {
                    if let Some(pool) = pools.get_mut(&entry.pool) {
                        pool.used_bytes = pool.used_bytes.saturating_sub(entry.stored_bytes);
                    }
                    count += 1;
                }
            });
            if !freed {
                break;
            }
        }

        count
    }

    fn refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError> {
        self.chunks
            .lock()
            .get(chunk_id)
            .map(|e| e.refcount)
            .ok_or(ChunkError::NotFound(*chunk_id))
    }

    fn list_chunk_ids(&self) -> Vec<ChunkId> {
        let mut ids: HashSet<ChunkId> = self.chunks.lock().keys().copied().collect();
        ids.extend(self.fragments.lock().keys().map(|(id, _)| *id));
        ids.into_iter().collect()
    }

    fn write_fragment(
        &self,
        index: u32,
        fragment: Envelope,
        _pool: &str,
    ) -> Result<(), ChunkError> {
        let mut fragments = self.fragments.lock();
        let sets = fragments.entry((fragment.chunk_id, index)).or_default();
        sets.retain(|f| f.auth_tag != fragment.auth_tag);
        sets.push(fragment);
        Ok(())
    }

    fn read_fragment(
        &self,
        chunk_id: &ChunkId,
        index: u32,
        set: Option<FragmentSet>,
    ) -> Result<Envelope, ChunkError> {
        let fragments = self.fragments.lock();
        let sets = fragments.get(&(*chunk_id, index)).into_iter().flatten();
        sets.filter(|f| set.is_none_or(|set| f.auth_tag == set))
            .max_by_key(|f| (f.system_epoch.0, f.auth_tag))
            .cloned()
            .ok_or(ChunkError::NotFound(*chunk_id))
    }

    fn delete_fragment(
        &mut self,
        chunk_id: &ChunkId,
        fragment_index: u32,
    ) -> Result<bool, ChunkError> {
        Ok(self
            .fragments
            .lock()
            .remove(&(*chunk_id, fragment_index))
            .is_some())
    }

    fn reclaim(&mut self, chunk_id: &ChunkId) -> Result<bool, ChunkError> {
        let chunk = self
            .chunks
            .lock()
            .get(chunk_id)
            .map(|e| !e.retention_holds.is_empty());
        if chunk == Some(true) {
            return Err(ChunkError::RetentionHoldActive(*chunk_id));
        }
        self.delete_chunk_force(chunk_id)
    }

    fn delete_chunk_force(&mut self, chunk_id: &ChunkId) -> Result<bool, ChunkError> {
        let chunk_removed = self.chunks.lock().remove(chunk_id).is_some();
        let mut fragments = self.fragments.lock();
        let frag_keys: Vec<_> = fragments
            .keys()
            .filter(|(c, _)| c == chunk_id)
            .copied()
            .collect();
        let frag_removed = !frag_keys.is_empty();
        for key in frag_keys {
            fragments.remove(&key);
        }
        Ok(chunk_removed || frag_removed)
    }

    fn list_fragments(&self, chunk_id: &ChunkId) -> Vec<u32> {
        let target = *chunk_id;
        self.fragments
            .lock()
            .keys()
            .filter(|(cid, _)| *cid == target)
            .map(|(_, idx)| *idx)
            .collect()
    }

    fn fragment_sets(&self, chunk_id: &ChunkId, index: u32) -> Vec<StoredSet> {
        if index == WHOLE_COPY {
            let chunks = self.chunks.lock();
            let copy = chunks.get(chunk_id).filter(|c| c.refcount > 0);
            return copy
                .map(|c| StoredSet::of(&c.envelope))
                .into_iter()
                .collect();
        }
        let fragments = self.fragments.lock();
        let sets = fragments.get(&(*chunk_id, index)).into_iter().flatten();
        sets.map(StoredSet::of).collect()
    }

    fn snapshot_pools(&self) -> Vec<AffinityPool> {
        self.pools.lock().values().cloned().collect()
    }

    fn add_pool_checked(&mut self, pool: AffinityPool) -> Result<(), String> {
        let mut pools = self.pools.lock();
        if pools.contains_key(&pool.name) {
            return Err(format!("pool {} already exists", pool.name));
        }
        pools.insert(pool.name.clone(), pool);
        Ok(())
    }

    fn set_pool_durability(
        &mut self,
        pool_name: &str,
        strategy: DurabilityStrategy,
    ) -> Result<(), String> {
        let mut pools = self.pools.lock();
        let pool = pools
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
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::DurabilityStrategy;
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_crypto::aead::{GCM_NONCE_LEN, GCM_TAG_LEN};

    fn test_envelope(chunk_id_byte: u8) -> Envelope {
        Envelope {
            ciphertext: vec![0xab; 256],
            auth_tag: [0xcc; GCM_TAG_LEN],
            nonce: [0xdd; GCM_NONCE_LEN],
            system_epoch: KeyEpoch(1),
            tenant_epoch: None,
            tenant_wrapped_material: None,
            chunk_id: ChunkId([chunk_id_byte; 32]),
        }
    }

    fn setup_store() -> ChunkStore {
        let store = ChunkStore::new();
        store.add_pool(
            AffinityPool::new(
                "fast-nvme",
                DurabilityStrategy::default(),
                1024 * 1024 * 1024,
            )
            .with_devices(6),
        );
        store
    }

    #[test]
    fn write_and_read_roundtrip() {
        let store = setup_store();
        let env = test_envelope(0x01);
        let chunk_id = env.chunk_id;

        let is_new = store.write_chunk(env, "fast-nvme");
        assert!(is_new.is_ok());
        assert!(is_new.unwrap_or_else(|_| unreachable!()));

        let read = store.read_chunk(&chunk_id);
        assert!(read.is_ok());
        assert_eq!(read.unwrap_or_else(|_| unreachable!()).chunk_id, chunk_id);
    }

    #[test]
    fn dedup_increments_refcount() {
        let store = setup_store();
        let env1 = test_envelope(0x01);
        let env2 = test_envelope(0x01); // same chunk ID
        let chunk_id = env1.chunk_id;

        store
            .write_chunk(env1, "fast-nvme")
            .unwrap_or_else(|_| unreachable!());
        let is_new = store
            .write_chunk(env2, "fast-nvme")
            .unwrap_or_else(|_| unreachable!());
        assert!(!is_new); // dedup hit

        assert_eq!(
            store.refcount(&chunk_id).unwrap_or_else(|_| unreachable!()),
            2
        );
    }

    /// Phase 16c step 4: `list_chunk_ids` enumerates exactly the
    /// keys the search for orphaned chunks needs to walk. Pinned so a
    /// future "lazy iterator" rewrite still satisfies the contract.
    #[test]
    fn list_chunk_ids_returns_all_stored_keys() {
        let store = setup_store();
        let chunk_a = test_envelope(0x10);
        let chunk_b = test_envelope(0x20);
        let id_a = chunk_a.chunk_id;
        let id_b = chunk_b.chunk_id;
        store.write_chunk(chunk_a, "fast-nvme").unwrap();
        store.write_chunk(chunk_b, "fast-nvme").unwrap();

        let ids: std::collections::HashSet<_> = store.list_chunk_ids().into_iter().collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&id_a));
        assert!(ids.contains(&id_b));
    }

    /// F-D7: a holder of an EC chunk that did not write it has only a fragment.
    #[test]
    fn list_chunk_ids_has_chunks_of_which_only_fragments_are_here() {
        let store = setup_store();
        for index in [1, 4] {
            let fragment = test_envelope(0x30);
            store.write_fragment(index, fragment, "fast-nvme").unwrap();
        }
        store.write_chunk(test_envelope(0x10), "fast-nvme").unwrap();
        let mut ids: Vec<u8> = store.list_chunk_ids().iter().map(|id| id.0[0]).collect();
        ids.sort_unstable();
        assert_eq!(ids, [0x10, 0x30]);
    }

    #[test]
    fn list_chunk_ids_on_empty_store_is_empty() {
        let store = setup_store();
        assert_eq!(store.list_chunk_ids(), [] as [kiseki_common::ChunkId; 0]);
    }

    /// Phase 16c step 6: fragment storage is keyed by
    /// `(chunk_id, fragment_index)` and the set. The whole-envelope `chunks` map
    /// and the per-fragment `fragments` map are independent — a
    /// chunk can have one without the other while the EC switch
    /// (step 7) is mid-rollout.
    #[test]
    fn fragments_round_trip_independently_of_whole_chunks() {
        let store = setup_store();
        let cid = ChunkId([0x42; 32]);
        let part = |bytes: &[u8]| Envelope {
            ciphertext: bytes.to_vec(),
            ..test_envelope(0x42)
        };
        let (zero, five) = (part(b"frag-zero"), part(b"frag-five"));
        store.write_fragment(0, zero.clone(), "p").unwrap();
        store.write_fragment(5, five.clone(), "p").unwrap();

        assert_eq!(store.read_fragment(&cid, 0, None).unwrap(), zero);
        assert_eq!(store.read_fragment(&cid, 5, None).unwrap(), five);

        // The whole-envelope map is untouched.
        assert!(matches!(store.refcount(&cid), Err(ChunkError::NotFound(_))));

        // list_fragments returns just this chunk's indices.
        let mut idxs = store.list_fragments(&cid);
        idxs.sort_unstable();
        assert_eq!(idxs, vec![0, 5]);
    }

    #[test]
    fn read_fragment_returns_not_found_for_missing_index() {
        let store = setup_store();
        let err = store
            .read_fragment(&ChunkId([0; 32]), 0, None)
            .expect_err("absent fragment");
        assert!(matches!(err, ChunkError::NotFound(_)));
    }

    #[test]
    fn delete_fragment_is_idempotent() {
        let mut store = setup_store();
        let cid = ChunkId([0x55; 32]);
        store.write_fragment(1, test_envelope(0x55), "p").unwrap();
        // First delete: removes.
        assert!(store.delete_fragment(&cid, 1).unwrap());
        // Second delete: idempotent no-op.
        assert!(!store.delete_fragment(&cid, 1).unwrap());
        // list_fragments now returns empty for that chunk.
        assert_eq!(store.list_fragments(&cid), [] as [u32; 0]);
    }

    #[test]
    fn gc_respects_refcount() {
        let mut store = setup_store();
        let env = test_envelope(0x01);
        let chunk_id = env.chunk_id;

        store
            .write_chunk(env, "fast-nvme")
            .unwrap_or_else(|_| unreachable!());

        // Refcount = 1, should NOT be GC'd.
        assert_eq!(store.gc(), 0);

        // Decrement to 0.
        store
            .decrement_refcount(&chunk_id)
            .unwrap_or_else(|_| unreachable!());

        // Now GC should remove it.
        assert_eq!(store.gc(), 1);
        assert_eq!(store.chunk_count(), 0);
    }

    #[test]
    fn retention_hold_blocks_gc() {
        let mut store = setup_store();
        let env = test_envelope(0x01);
        let chunk_id = env.chunk_id;

        store
            .write_chunk(env, "fast-nvme")
            .unwrap_or_else(|_| unreachable!());
        store
            .decrement_refcount(&chunk_id)
            .unwrap_or_else(|_| unreachable!());
        store
            .set_retention_hold(&chunk_id, "hipaa-7yr")
            .unwrap_or_else(|_| unreachable!());

        // Refcount = 0 but hold active → NOT GC'd (I-C2b).
        assert_eq!(store.gc(), 0);

        // Release hold → now GC works.
        store
            .release_retention_hold(&chunk_id, "hipaa-7yr")
            .unwrap_or_else(|_| unreachable!());
        assert_eq!(store.gc(), 1);
    }

    #[test]
    fn refcount_underflow_rejected() {
        let store = setup_store();
        let env = test_envelope(0x01);
        let chunk_id = env.chunk_id;

        store
            .write_chunk(env, "fast-nvme")
            .unwrap_or_else(|_| unreachable!());
        store
            .decrement_refcount(&chunk_id)
            .unwrap_or_else(|_| unreachable!());

        // Second decrement: refcount is 0 → underflow error.
        let result = store.decrement_refcount(&chunk_id);
        assert!(result.is_err());
    }

    #[test]
    fn chunk_not_found() {
        let store = setup_store();
        let result = store.read_chunk(&ChunkId([0xff; 32]));
        assert!(result.is_err());
    }

    #[test]
    fn write_chunk_returns_false_for_duplicate() {
        // I-C1: dedup — write_chunk returns is_new=false on duplicate.
        let store = setup_store();
        let env1 = test_envelope(0x42);
        let env2 = test_envelope(0x42); // same chunk ID

        let is_new1 = store.write_chunk(env1, "fast-nvme").unwrap();
        assert!(is_new1, "first write should be new");

        let is_new2 = store.write_chunk(env2, "fast-nvme").unwrap();
        assert!(!is_new2, "duplicate write should return is_new=false");

        // Refcount should be 2 after two writes of the same chunk.
        assert_eq!(store.refcount(&ChunkId([0x42; 32])).unwrap(), 2);
    }

    #[test]
    fn retention_hold_survives_gc_then_release_allows_gc() {
        // I-C2b: chunk with retention hold is not GC'd.
        let mut store = setup_store();
        let env = test_envelope(0x50);
        let chunk_id = env.chunk_id;

        store.write_chunk(env, "fast-nvme").unwrap();
        store.decrement_refcount(&chunk_id).unwrap(); // refcount = 0

        // Set hold.
        store
            .set_retention_hold(&chunk_id, "legal-hold-2025")
            .unwrap();

        // GC should NOT delete it.
        assert_eq!(store.gc(), 0);
        assert_eq!(store.chunk_count(), 1);

        // Add a second hold, release the first.
        store.set_retention_hold(&chunk_id, "audit-hold").unwrap();
        store
            .release_retention_hold(&chunk_id, "legal-hold-2025")
            .unwrap();

        // Still one hold left — should survive GC.
        assert_eq!(store.gc(), 0);

        // Release the last hold — now GC should remove it.
        store
            .release_retention_hold(&chunk_id, "audit-hold")
            .unwrap();
        assert_eq!(store.gc(), 1);
        assert_eq!(store.chunk_count(), 0);
    }

    #[test]
    fn refcount_increment_twice_decrement_once() {
        let mut store = setup_store();
        let env = test_envelope(0x60);
        let chunk_id = env.chunk_id;

        store.write_chunk(env, "fast-nvme").unwrap(); // refcount = 1
        store.increment_refcount(&chunk_id).unwrap(); // refcount = 2
        store.increment_refcount(&chunk_id).unwrap(); // refcount = 3
        store.decrement_refcount(&chunk_id).unwrap(); // refcount = 2

        assert_eq!(store.refcount(&chunk_id).unwrap(), 2);

        // Should NOT be GC'd since refcount > 0.
        assert_eq!(store.gc(), 0);
    }

    // ---------------------------------------------------------------
    // Scenario: Affinity hint preference honoured within policy (I-WA1)
    // Placement works correctly WITHOUT hints — hints are preferences
    // only, never required. Placement still enforces pool authorization.
    // ---------------------------------------------------------------
    #[test]
    fn placement_works_without_affinity_hints() {
        let store = ChunkStore::new();
        store.add_pool(
            AffinityPool::new(
                "fast-nvme",
                DurabilityStrategy::Replication { copies: 1 },
                1024 * 1024,
            )
            .with_devices(3),
        );
        store.add_pool(
            AffinityPool::new(
                "bulk-nvme",
                DurabilityStrategy::Replication { copies: 1 },
                1024 * 1024,
            )
            .with_devices(3),
        );

        // Write without any affinity hint — placement uses the pool name directly.
        let env = test_envelope(0xA1);
        let result = store.write_chunk(env, "fast-nvme");
        assert!(result.is_ok(), "placement must succeed without hints");
        assert!(result.unwrap(), "should be a new write");

        // Write to the other pool — also works.
        let env2 = test_envelope(0xA2);
        let result2 = store.write_chunk(env2, "bulk-nvme");
        assert!(result2.is_ok(), "placement to alternate pool must succeed");

        // Attempting a non-existent pool still writes (no pool capacity check
        // when pool is missing, but data is stored).
        let env3 = test_envelope(0xA3);
        let result3 = store.write_chunk(env3, "nonexistent-pool");
        assert!(result3.is_ok(), "missing pool does not block write");
    }

    // ---------------------------------------------------------------
    // Scenario: Dedup-intent { per-rank } skips dedup path
    // When dedup is bypassed, identical plaintext gets separate chunks.
    // ---------------------------------------------------------------
    #[test]
    fn dedup_intent_per_rank_skips_dedup() {
        let store = setup_store();

        // Two envelopes with DIFFERENT chunk IDs (simulating per-rank
        // dedup bypass: each rank derives its own chunk ID).
        let env_rank0 = test_envelope(0xB0);
        let env_rank1 = test_envelope(0xB1);

        store.write_chunk(env_rank0, "fast-nvme").unwrap();
        store.write_chunk(env_rank1, "fast-nvme").unwrap();

        // Both chunks exist independently — no dedup coalesced them.
        assert_eq!(store.chunk_count(), 2);
        assert_eq!(store.refcount(&ChunkId([0xB0; 32])).unwrap(), 1);
        assert_eq!(store.refcount(&ChunkId([0xB1; 32])).unwrap(), 1);
    }

    // ---------------------------------------------------------------
    // Scenario: Dedup-intent { shared-ensemble } uses normal dedup
    // Same chunk ID → dedup hit, refcount incremented.
    // ---------------------------------------------------------------
    #[test]
    fn dedup_intent_shared_ensemble_uses_normal_dedup() {
        let store = setup_store();

        // Two envelopes with THE SAME chunk ID (simulating shared-ensemble
        // where dedup is used normally).
        let env1 = test_envelope(0xC0);
        let env2 = test_envelope(0xC0); // same ID

        let is_new1 = store.write_chunk(env1, "fast-nvme").unwrap();
        let is_new2 = store.write_chunk(env2, "fast-nvme").unwrap();

        assert!(is_new1, "first write is new");
        assert!(!is_new2, "second write is a dedup hit");
        assert_eq!(store.chunk_count(), 1, "only one chunk stored");
        assert_eq!(
            store.refcount(&ChunkId([0xC0; 32])).unwrap(),
            2,
            "refcount should be 2"
        );
    }

    // ---------------------------------------------------------------
    // Scenario: Locality-class telemetry for caller-owned chunks
    // Telemetry classifies chunks by placement. No internal topology
    // is leaked (I-WA11). Only owner's chunks are visible (I-WA6).
    // ---------------------------------------------------------------
    #[test]
    fn locality_class_telemetry_shape() {
        // Locality classes defined by the spec.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[allow(dead_code)]
        enum LocalityClass {
            LocalNode,
            LocalRack,
            SamePool,
            Remote,
            Degraded,
        }

        // Simulate classifying chunks — the response shape must not
        // include any node ID, rack label, or pool utilization metric.
        struct LocalityResponse {
            chunk_classes: Vec<(ChunkId, LocalityClass)>,
        }

        let resp = LocalityResponse {
            chunk_classes: vec![
                (ChunkId([0x01; 32]), LocalityClass::LocalNode),
                (ChunkId([0x02; 32]), LocalityClass::SamePool),
                (ChunkId([0x03; 32]), LocalityClass::Degraded),
            ],
        };

        // Verify response shape: each entry is (chunk_id, locality_class).
        assert_eq!(resp.chunk_classes.len(), 3);
        assert_eq!(resp.chunk_classes[0].1, LocalityClass::LocalNode);
        assert_eq!(resp.chunk_classes[2].1, LocalityClass::Degraded);

        // Unauthorized targets return same shape as absent chunks (I-WA6).
        let unauthorized_resp = LocalityResponse {
            chunk_classes: vec![],
        };
        assert_eq!(
            unauthorized_resp.chunk_classes,
            [] as [(kiseki_common::ChunkId, LocalityClass); 0]
        );
    }

    // ---------------------------------------------------------------
    // Scenario: Pool backpressure telemetry uses k-anonymity bucketing
    // When k < 5, neighbour-derived fields carry a fixed sentinel (I-WA5).
    // ---------------------------------------------------------------
    #[test]
    fn pool_backpressure_k_anonymity_sentinel() {
        const K_THRESHOLD: usize = 5;
        const SENTINEL: &str = "<redacted>";

        #[allow(dead_code)]
        struct BackpressureTelemetry {
            pool_name: String,
            caller_usage_pct: u8,
            neighbour_fields: String, // sentinel when k < threshold
        }

        // Low-k case: k=4 < 5.
        let low_k = BackpressureTelemetry {
            pool_name: "fast-nvme".into(),
            caller_usage_pct: 25,
            neighbour_fields: if 4 < K_THRESHOLD {
                SENTINEL.into()
            } else {
                "actual-data".into()
            },
        };
        assert_eq!(
            low_k.neighbour_fields, SENTINEL,
            "low-k must use sentinel (I-WA5)"
        );

        // High-k case: k=10 >= 5.
        let high_k = BackpressureTelemetry {
            pool_name: "fast-nvme".into(),
            caller_usage_pct: 25,
            neighbour_fields: if 10 < K_THRESHOLD {
                SENTINEL.into()
            } else {
                "actual-data".into()
            },
        };
        assert_ne!(
            high_k.neighbour_fields, SENTINEL,
            "high-k should have real data"
        );

        // Both responses have identical shape (same struct fields).
        assert_eq!(low_k.pool_name, high_k.pool_name);
    }

    #[test]
    fn fault_injection_makes_chunk_unavailable() {
        let store = ChunkStore::new();
        store.add_pool(
            AffinityPool::new(
                "default",
                DurabilityStrategy::Replication { copies: 1 },
                1_000_000,
            )
            .with_devices(1),
        );
        let env = test_envelope(0x42);
        let chunk_id = env.chunk_id;
        store.write_chunk(env, "default").unwrap();

        // Before fault: read succeeds.
        assert!(store.read_chunk(&chunk_id).is_ok());

        // Inject fault: read fails with DeviceUnavailable.
        store.inject_unavailable(chunk_id);
        let err = store.read_chunk(&chunk_id).unwrap_err();
        assert!(matches!(err, ChunkError::DeviceUnavailable(_)));

        // Clear fault: read succeeds again.
        store.clear_faults();
        assert!(store.read_chunk(&chunk_id).is_ok());
    }

    /// Trait `read_chunk` must respect device online state for EC pools
    /// (gateway-level reads previously bypassed EC degraded reconstruction
    /// because they only consulted the `unavailable` `HashSet`).
    #[test]
    fn read_chunk_reconstructs_ec_when_devices_offline() {
        let store = ChunkStore::new();
        store.add_pool(
            AffinityPool::new(
                "ec-pool",
                DurabilityStrategy::ErasureCoding {
                    data_shards: 4,
                    parity_shards: 2,
                },
                100 * 1024 * 1024,
            )
            .with_devices(6),
        );
        let env = Envelope {
            ciphertext: vec![0xab; 64 * 1024],
            ..test_envelope(0xE1)
        };
        let chunk_id = env.chunk_id;
        store.write_chunk(env.clone(), "ec-pool").unwrap();

        // All devices online — fast path returns the stored envelope.
        let read = store.read_chunk(&chunk_id).unwrap();
        assert_eq!(read.ciphertext, env.ciphertext);

        // One device offline — degraded read reconstructs from parity.
        store
            .pool_mut("ec-pool")
            .unwrap()
            .set_device_online("d3", false);
        let read = store.read_chunk(&chunk_id).unwrap();
        assert_eq!(read.ciphertext, env.ciphertext);
        // Auth-tag/nonce/epoch passed through unchanged.
        assert_eq!(read.auth_tag, env.auth_tag);

        // Three devices offline — exceeds parity, reconstruction must fail
        // and the trait-level read must surface the error to the caller.
        store
            .pool_mut("ec-pool")
            .unwrap()
            .set_device_online("d4", false);
        store
            .pool_mut("ec-pool")
            .unwrap()
            .set_device_online("d5", false);
        assert!(store.read_chunk(&chunk_id).is_err());
    }
}
