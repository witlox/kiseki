//! Async-trait wrapper around the sync [`ChunkOps`] interface.
//!
//! Phase 16a — D-7 (revised 2026-05-05 perf spike). The cluster
//! fabric layer is async (gRPC), but every existing local store
//! implements the sync [`ChunkOps`] trait. [`SyncBridge`] owns the
//! inner store behind a `parking_lot::Mutex` and dispatches each
//! sync call **inline** on the calling tokio task — no
//! `spawn_blocking`, no `tokio::sync::Mutex`. Profile evidence
//! (2026-05-05 in-process flamegraph) showed the original spawn-
//! blocking + tokio-Mutex round-trip was ~30 % of PUT-path CPU even
//! for in-memory work that takes microseconds.
//!
//! Trade-off: if the inner store does slow IO (fjall fsync under
//! contention), the `parking_lot` guard is held across that IO and
//! other writers park. For the single-node persistent backend that
//! ships today, fjall commits are sub-millisecond at the workloads
//! we measure. If a production deployment shows reactor stalls
//! under sustained-fsync contention, revisit by reintroducing the
//! `spawn_blocking` path selectively.

use std::sync::Arc;

use async_trait::async_trait;
use kiseki_common::ids::ChunkId;
use kiseki_crypto::envelope::Envelope;

use crate::error::ChunkError;
use crate::reclaim_fence::Cover;
use crate::store::{ChunkOps, FragmentSet, StoredSet};

/// The answer to [`AsyncChunkOps::is_held`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    /// Enough nodes said that they have it.
    Yes,
    /// Too many nodes said that they do not.
    No,
    /// Too few nodes answered.
    Unknown,
}

impl Held {
    /// The answer of a store that knows.
    #[must_use]
    pub fn of(held: bool) -> Self {
        if held {
            Self::Yes
        } else {
            Self::No
        }
    }
}

/// Async parallel of [`ChunkOps`]. Methods take `&self` (interior
/// mutability is the implementer's concern — [`SyncBridge`] uses
/// a `tokio::sync::Mutex`; `ClusteredChunkStore` uses internal
/// state plus per-peer fabric calls).
#[async_trait]
pub trait AsyncChunkOps: Send + Sync {
    /// Write a chunk. Returns `true` if newly stored, `false` on
    /// dedup hit (refcount bumped).
    async fn write_chunk(&self, envelope: Envelope, pool: &str) -> Result<bool, ChunkError>;

    /// As [`Self::write_chunk`], for a write whose row will say that the chunk
    /// is at `place` (I-L5). Where a chunk belongs can change between two
    /// looks, so the writer looks once.
    async fn write_chunk_at(
        &self,
        envelope: Envelope,
        pool: &str,
        _place: &[u64],
    ) -> Result<bool, ChunkError> {
        self.write_chunk(envelope, pool).await
    }

    /// Read a chunk by ID.
    ///
    /// `original_len` is the chunk's exact ciphertext length (== plaintext
    /// length; this AEAD stores the tag separately, see
    /// `kiseki_crypto::envelope`). The caller — the gateway — knows it from
    /// the object composition, which is Raft-replicated to every node, so
    /// it is available on any reader regardless of whether that node holds
    /// a fragment. The EC read path needs it to trim the reassembled stripe
    /// to the exact length; without it `read_chunk_ec` falls back to a
    /// strip-trailing-zeros heuristic that corrupts ciphertext ending in
    /// `0x00` (GH #107). Pass `None` only when the length is genuinely
    /// unknown (tests, non-EC stores that ignore it).
    async fn read_chunk(
        &self,
        chunk_id: &ChunkId,
        original_len: Option<u64>,
    ) -> Result<Envelope, ChunkError>;

    /// Increment refcount for an existing chunk.
    async fn increment_refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError>;

    /// Atomic dedup pre-flight: increment refcount if chunk exists,
    /// else return `Ok(None)`. Single round-trip vs the two-step
    /// `refcount` + `increment_refcount` path.
    async fn try_increment_if_exists(&self, chunk_id: &ChunkId) -> Result<Option<u64>, ChunkError>;

    /// Register a `chunk_id` in the dedup index without device I/O.
    /// Called by the cluster wrapper after a successful EC fragment
    /// fan; without it the dedup index stays empty in EC mode and the
    /// gateway re-encrypts + re-fans the same content on every PUT.
    /// Defaults to the trait error so non-cluster backends don't
    /// have to implement it.
    ///
    /// # Errors
    /// Backends may return `ChunkError::Io` on refcount overflow or
    /// meta-store persistence failure.
    async fn register_ec_chunk(
        &self,
        _envelope: &kiseki_crypto::envelope::Envelope,
        _pool: &str,
    ) -> Result<bool, ChunkError> {
        Err(ChunkError::Io(
            "register_ec_chunk not supported on this AsyncChunkOps".into(),
        ))
    }

    /// Decrement refcount. Returns the new refcount.
    async fn decrement_refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError>;

    /// Set a retention hold on a chunk (I-C2b).
    async fn set_retention_hold(
        &self,
        chunk_id: &ChunkId,
        hold_name: &str,
    ) -> Result<(), ChunkError>;

    /// Release a retention hold.
    async fn release_retention_hold(
        &self,
        chunk_id: &ChunkId,
        hold_name: &str,
    ) -> Result<(), ChunkError>;

    /// Run GC: delete chunks with refcount=0 and no retention holds.
    /// Returns the number of chunks deleted.
    async fn gc(&self) -> u64;

    /// Get the refcount for a chunk.
    async fn refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError>;

    /// Storage capacity + dedup statistics. Default returns zeroes;
    /// persistent backends report real device capacity + dedup.
    async fn storage_stats(&self) -> crate::store::StorageStats {
        crate::store::StorageStats::default()
    }

    /// What the chunks and fragments of [`crate::AUDIT_SEGMENTS`] take on each device that is
    /// there. Goes through all of them: not for every request.
    async fn segments_on_devices(&self) -> Vec<crate::store::OnDevice> {
        Vec::new()
    }

    /// Phase 16c step 1: fan a `DeleteFragment` out to every cluster
    /// peer that holds a copy of `chunk_id`. Default no-op so the
    /// in-memory + persistent stores (which know about no peers) stay
    /// untouched. The cluster-fabric impl
    /// (`kiseki_chunk_cluster::ClusteredChunkStore`) overrides this to
    /// call `peer.delete_fragment` on every configured peer.
    async fn delete_distributed(
        &self,
        _chunk_id: &ChunkId,
        _tenant_id: kiseki_common::ids::OrgId,
    ) -> Result<(), ChunkError> {
        Ok(())
    }

    /// Phase 16c step 4: enumerate every chunk currently held by
    /// the local store. Used by the search for orphaned chunks to walk
    /// the candidate set. Default empty.
    async fn list_chunk_ids(&self) -> Vec<ChunkId> {
        Vec::new()
    }

    /// See `ChunkOps::write_fragment`.
    async fn write_fragment(
        &self,
        _index: u32,
        _fragment: Envelope,
        _pool: &str,
    ) -> Result<(), ChunkError> {
        Err(ChunkError::Io("write_fragment not implemented".into()))
    }

    /// See `ChunkOps::read_fragment`.
    async fn read_fragment(
        &self,
        chunk_id: &ChunkId,
        _index: u32,
        _set: Option<FragmentSet>,
    ) -> Result<Envelope, ChunkError> {
        Err(ChunkError::NotFound(*chunk_id))
    }

    /// See `ChunkOps::fragment_sets`.
    async fn fragment_sets(&self, _chunk_id: &ChunkId, _index: u32) -> Vec<StoredSet> {
        Vec::new()
    }

    /// The system epochs that this node's parts of the chunk are sealed under. For somebody who
    /// looks on: unlike [`Self::fragment_sets`] it keeps nothing for a grace period, so the
    /// parts can be gone at once.
    async fn epochs_seen(&self, _chunk_id: &ChunkId) -> std::collections::BTreeSet<u64> {
        std::collections::BTreeSet::new()
    }

    /// See `ChunkOps::sealed_under`.
    async fn sealed_under(&self, _up_to: u64) -> Result<crate::SealedUnder, ChunkError> {
        Err(ChunkError::Io("sealed_under not implemented".into()))
    }

    /// See `ChunkOps::keep_durably`.
    async fn keep_durably(
        &self,
        _index: u32,
        _part: Envelope,
        _pool: &str,
        _digest: [u8; 32],
    ) -> Result<(), ChunkError> {
        Err(ChunkError::Io("keep_durably not implemented".into()))
    }

    /// See `ChunkOps::drop_older`.
    async fn drop_older(
        &self,
        _chunk_id: &ChunkId,
        _index: u32,
        _kept: FragmentSet,
        _up_to: u64,
    ) -> Result<bool, ChunkError> {
        Err(ChunkError::Io("drop_older not implemented".into()))
    }

    /// Phase 16c step 6: delete one EC fragment. Idempotent.
    async fn delete_fragment(
        &self,
        _chunk_id: &ChunkId,
        _fragment_index: u32,
    ) -> Result<bool, ChunkError> {
        Ok(false)
    }

    /// Phase 16c step 6: list every `fragment_index` held for a chunk.
    async fn list_fragments(&self, _chunk_id: &ChunkId) -> Vec<u32> {
        Vec::new()
    }

    /// See `ChunkOps::holds_fragment`.
    async fn holds_fragment(&self, chunk_id: &ChunkId, fragment_index: u32) -> bool {
        let sets = self.fragment_sets(chunk_id, fragment_index);
        !sets.await.is_empty()
    }

    /// Test-only: hard-remove a chunk from local storage regardless
    /// of refcount and irrespective of which write path
    /// (`write_chunk` whole-envelope or `write_fragment` shard) was
    /// used. See `ChunkOps::delete_chunk_force` for the rationale —
    /// only callable through the `DELETE /admin/test/chunk/...`
    /// endpoint, which is itself gated by `KISEKI_ENABLE_TEST_KNOBS=1`.
    async fn delete_chunk_force(&self, _chunk_id: &ChunkId) -> Result<bool, ChunkError> {
        Err(ChunkError::Io(
            "delete_chunk_force not implemented for this AsyncChunkOps".into(),
        ))
    }

    /// Whether this node may free any such chunk now (I-C2b). A refusal is no
    /// verdict on any single one.
    async fn may_reclaim(&self, _cover: Cover) -> bool {
        true
    }

    /// Free this node's copy of a chunk whose grace period was over at `then`
    /// ([`crate::dying`]), when the caller last made sure of its references.
    /// `None` if it was not; else whether something was here.
    async fn free_dying(
        &self,
        _cover: Cover,
        _chunk_id: &ChunkId,
        _then: std::time::Instant,
    ) -> Result<Option<bool>, ChunkError> {
        Ok(None)
    }

    /// As [`Self::free_dying`], for a chunk that no row ever named (F-D7): only
    /// if nobody has relied on it for `ttl` either.
    async fn free_orphan(
        &self,
        _chunk_id: &ChunkId,
        _then: std::time::Instant,
        _ttl: std::time::Duration,
    ) -> Result<Option<bool>, ChunkError> {
        Ok(None)
    }

    /// The nodes that hold the chunk's slots, if they are not the ones that a
    /// write of today computes: the row of a write that names it says these.
    fn placed_elsewhere(&self, _chunk_id: &ChunkId) -> Option<Vec<u64>> {
        None
    }

    /// Whether enough nodes hold the chunk for a write to name it without
    /// sending it. A store without peers is enough by itself.
    async fn is_held(&self, chunk_id: &ChunkId) -> Held {
        Held::of(self.refcount(chunk_id).await.is_ok())
    }

    /// As [`Self::is_held`], for a write whose row will say `place`.
    async fn is_held_at(&self, chunk_id: &ChunkId, _place: &[u64]) -> Held {
        self.is_held(chunk_id).await
    }

    /// Asks **every** node that has the chunk for it, so that each keeps what it has for as long
    /// as if it had been written now: for one that will be named much later.
    async fn keep(&self, chunk_id: &ChunkId, place: &[u64]) {
        self.is_held_at(chunk_id, place).await;
    }

    /// As [`Self::try_increment_if_exists`], for a write whose row will say
    /// `place`.
    async fn try_increment_at(
        &self,
        chunk_id: &ChunkId,
        _place: &[u64],
    ) -> Result<Option<u64>, ChunkError> {
        self.try_increment_if_exists(chunk_id).await
    }

    /// Snapshot every affinity pool with its current device list.
    /// Used by the storage-admin RPCs (ADR-025 W2 `ListPools` /
    /// `ListDevices` / `ClusterStatus`).
    ///
    /// The default impl returns an empty vec — implementations that
    /// don't track pools (e.g. test-only stubs) opt out by leaving
    /// it. `ChunkStore` and `PersistentChunkStore` both override.
    async fn snapshot_pools(&self) -> Vec<crate::pool::AffinityPool> {
        Vec::new()
    }

    /// Hot-path variant for the chunk-write code path. See
    /// [`crate::store::ChunkOps::snapshot_pools_arc`] for the rationale.
    /// Default impl wraps `snapshot_pools().await`; concrete stores
    /// that cache the snapshot internally override to avoid the
    /// per-call Vec clone.
    async fn snapshot_pools_arc(&self) -> std::sync::Arc<Vec<crate::pool::AffinityPool>> {
        std::sync::Arc::new(self.snapshot_pools().await)
    }

    /// Find a single device by id across every pool. Returns the
    /// pool name + device. Used by `GetDevice`.
    /// Default impl scans `snapshot_pools()`.
    async fn find_device(&self, device_id: &str) -> Option<(String, crate::pool::PoolDevice)> {
        for pool in self.snapshot_pools().await {
            if let Some(d) = pool.devices.iter().find(|d| d.id == device_id).cloned() {
                return Some((pool.name, d));
            }
        }
        None
    }

    /// Add a brand-new pool (ADR-025 W5 — `CreatePool`). Returns
    /// `Err` with a human-readable reason if a pool by that name
    /// already exists; default impl rejects everything (test-only
    /// stubs opt into the no-op behavior). `ChunkStore` /
    /// `PersistentChunkStore` override to actually mutate.
    async fn add_pool(&self, _pool: crate::pool::AffinityPool) -> Result<(), String> {
        Err("add_pool not supported by this AsyncChunkOps impl".to_owned())
    }

    /// Replace a pool's durability strategy (ADR-025 W5 —
    /// `SetPoolDurability`). Returns `Err` if pool doesn't exist
    /// or the pool isn't empty (`used_bytes > 0`).
    async fn set_pool_durability(
        &self,
        _pool_name: &str,
        _strategy: crate::pool::DurabilityStrategy,
    ) -> Result<(), String> {
        Err("set_pool_durability not supported by this AsyncChunkOps impl".to_owned())
    }
}

/// So many segments are looked up at a time.
const SEGMENT_PARTS: usize = 256;

/// Adapter that exposes any sync [`ChunkOps`] as [`AsyncChunkOps`].
///
/// The inner store sits behind an `Arc<parking_lot::Mutex<T>>` and
/// each async method runs the inner sync op **inline** on the
/// calling tokio task — no `spawn_blocking`, no `tokio::sync::Mutex`.
/// Profile evidence (2026-05-05 in-process flamegraph) showed the
/// previous design's spawn-blocking + tokio-Mutex round-trip was
/// ~30 % of PUT-path CPU even for in-memory work.
///
/// The `Arc<parking_lot::RwLock<T>>` lets multiple [`SyncBridge`]
/// clones share the same inner store while still satisfying
/// [`AsyncChunkOps`]'s `&self` signature. Reads (`read_chunk`,
/// `refcount`, `list_chunk_ids`, `list_fragments`, `read_fragment`,
/// `snapshot_pools`) take a read lock so parallel readers proceed
/// concurrently.
///
/// GH #137: the data-path writes (`write_chunk`, `increment_refcount`,
/// `decrement_refcount`, `write_fragment`)
/// now take `&self` on the inner store, so they take a **read** lock
/// here too — concurrent writers share the read lock and parallelize,
/// relying on the inner store's fine-grained interior locks for
/// correctness (the persistent store releases its chunk-index mutex
/// across device I/O). The outer write lock is reserved for the rare
/// admin mutations (`add_pool`, `add_device`, `remove_device`,
/// `set_pool_durability`, `delete_chunk_force`, `delete_fragment`,
/// `gc`) that still take `&mut self` on the inner store.
pub struct SyncBridge<T: ChunkOps + Send + Sync + 'static> {
    inner: Arc<parking_lot::RwLock<T>>,
    /// ADR-051 rev 2 Alternative C (D28e): every physical reclaim on this
    /// node passes through `gc` or `delete_fragment` here, so this is
    /// where a retention hold stops it. `None` (tests, single-purpose
    /// stores) never refuses.
    fence: Option<Arc<crate::ReclaimFence>>,
    /// Set where the replicated chunk rows decide what is freed (I-C2).
    dying: Option<Arc<crate::dying::DyingChunks>>,
}

impl<T: ChunkOps + Send + Sync + 'static> SyncBridge<T> {
    /// Wrap a sync chunk store as an async one.
    #[must_use]
    pub fn new(inner: T) -> Self {
        Self {
            inner: Arc::new(parking_lot::RwLock::new(inner)),
            fence: None,
            dying: None,
        }
    }

    /// Let `dying` decide which chunks may be freed.
    #[must_use]
    pub fn with_dying(mut self, dying: Arc<crate::dying::DyingChunks>) -> Self {
        self.dying = Some(dying);
        self
    }

    fn relied_on(&self, chunk_id: &ChunkId) {
        if let Some(d) = self.dying.as_ref() {
            d.renew(chunk_id);
        }
    }

    /// What the store answers when asked whether it has the chunk. If it
    /// does, it keeps it for a grace period from here: the store's lock is
    /// held, so no free comes in between.
    fn has(&self, chunk_id: &ChunkId, ask: impl FnOnce(&T) -> bool) -> bool {
        let inner = self.inner.read();
        let has = ask(&inner);
        if has {
            self.relied_on(chunk_id);
        }
        has
    }

    /// Store bytes of the chunk, and keep it for a grace period from the
    /// answer: as in [`Self::has`], no free comes in between.
    fn storing<R>(&self, chunk_id: &ChunkId, store: impl FnOnce(&T) -> R) -> R {
        let inner = self.inner.read();
        let stored = store(&inner);
        self.relied_on(chunk_id);
        stored
    }

    /// Refuse physical reclaim (`gc`, `delete_fragment`) while `fence`
    /// is closed.
    #[must_use]
    pub fn with_reclaim_fence(mut self, fence: Arc<crate::ReclaimFence>) -> Self {
        self.fence = Some(fence);
        self
    }

    /// Run one reclaim on the inner store inside the fence: refused with
    /// `RetentionHoldActive` while the fence is closed, and the fence
    /// cannot close until it returns.
    ///
    /// Lock order is store, then the fence's gate, as in `gc`: nothing
    /// holds the gate while waiting for the store (re-review of the I-C2b
    /// fix, C1: the reverse order deadlocked against a GC sweep and a
    /// fence writer).
    fn fenced<R>(
        &self,
        cover: Cover,
        chunk_id: &ChunkId,
        op: impl FnOnce(&mut T) -> Result<R, ChunkError>,
    ) -> Result<R, ChunkError> {
        let mut inner = self.inner.write();
        let Some(f) = self.fence.as_ref() else {
            return op(&mut inner);
        };
        let mut op = Some(op);
        let mut out = None;
        let ran = f.reclaim(cover, &mut || {
            if let Some(op) = op.take() {
                out = Some(op(&mut inner));
            }
        });
        let refused = Err(ChunkError::RetentionHoldActive(*chunk_id));
        out.filter(|_| ran).unwrap_or(refused)
    }

    /// Free the chunk if it is `due`. That is looked at again under the
    /// store's exclusive lock: a write that comes after this look stores its
    /// bytes after the free.
    fn free_if(
        &self,
        cover: Cover,
        chunk_id: &ChunkId,
        due: impl FnOnce(&crate::dying::DyingChunks) -> bool,
    ) -> Result<Option<bool>, ChunkError> {
        let Some(dying) = self.dying.as_ref() else {
            return Ok(None);
        };
        self.fenced(cover, chunk_id, |inner| {
            if !due(dying) {
                return Ok(None);
            }
            let freed = inner.reclaim(chunk_id)?;
            dying.unmark(chunk_id);
            Ok(Some(freed))
        })
    }

    /// Borrow the inner lock (test helper / integration glue).
    #[must_use]
    pub fn inner(&self) -> Arc<parking_lot::RwLock<T>> {
        Arc::clone(&self.inner)
    }
}

impl SyncBridge<crate::PersistentChunkStore> {
    /// What empties the store's devices, under the fence that the store has now.
    #[must_use]
    pub fn evacuator(&self) -> crate::persistent_store::Evacuator {
        crate::persistent_store::Evacuator::new(self.inner(), self.fence.clone())
    }
}

/// Wrap any `T: ChunkOps + Send + Sync + 'static` as a shared async store.
/// Convenience for the gateway's `Arc<dyn AsyncChunkOps>` slot.
pub fn arc_async<T: ChunkOps + Send + Sync + 'static>(inner: T) -> Arc<dyn AsyncChunkOps> {
    Arc::new(SyncBridge::new(inner))
}

#[async_trait]
impl<T: ChunkOps + Send + Sync + 'static> AsyncChunkOps for SyncBridge<T> {
    async fn write_chunk(&self, envelope: Envelope, pool: &str) -> Result<bool, ChunkError> {
        // GH #137: `&self` on the inner store → read lock here so
        // concurrent writers parallelize on the inner interior locks.
        let chunk_id = envelope.chunk_id;
        self.storing(&chunk_id, |inner| inner.write_chunk(envelope, pool))
    }

    async fn read_chunk(
        &self,
        chunk_id: &ChunkId,
        _original_len: Option<u64>,
    ) -> Result<Envelope, ChunkError> {
        // The local sync store holds the whole chunk; no EC reassembly,
        // so `original_len` is irrelevant here.
        self.inner.read().read_chunk(chunk_id)
    }

    async fn increment_refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError> {
        // GH #137: `&self` on the inner store → read lock here.
        self.inner.read().increment_refcount(chunk_id)
    }

    async fn try_increment_if_exists(&self, chunk_id: &ChunkId) -> Result<Option<u64>, ChunkError> {
        // GH #137: the atomic check-and-increment is now `&self` on the
        // inner store (one chunk-index critical section, no I/O) → read
        // lock here, so the gateway's per-write dedup preflight no longer
        // serializes every writer through the exclusive lock.
        let inner = self.inner.read();
        let found = inner.try_increment_if_exists(chunk_id)?;
        if found.is_some() {
            self.relied_on(chunk_id);
        }
        Ok(found)
    }

    async fn register_ec_chunk(
        &self,
        envelope: &kiseki_crypto::envelope::Envelope,
        pool: &str,
    ) -> Result<bool, ChunkError> {
        // Mirrors the `try_increment_if_exists` lock shape: the
        // inner-store method is `&self` (chunk-index critical section
        // only), so a read lock here is enough.
        self.storing(&envelope.chunk_id, |s| s.register_ec_chunk(envelope, pool))
    }

    async fn decrement_refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError> {
        // GH #137: `&self` on the inner store → read lock here.
        self.inner.read().decrement_refcount(chunk_id)
    }

    async fn set_retention_hold(
        &self,
        chunk_id: &ChunkId,
        hold_name: &str,
    ) -> Result<(), ChunkError> {
        self.inner.write().set_retention_hold(chunk_id, hold_name)
    }

    async fn release_retention_hold(
        &self,
        chunk_id: &ChunkId,
        hold_name: &str,
    ) -> Result<(), ChunkError> {
        self.inner
            .write()
            .release_retention_hold(chunk_id, hold_name)
    }

    async fn gc(&self) -> u64 {
        match self.fence.as_ref() {
            // I-C2b: each chunk is freed inside the fence, so a hold that
            // arrives mid-sweep stops the sweep.
            Some(f) => self
                .inner
                .write()
                .gc_fenced(&|free| f.reclaim(Cover::Holds, free)),
            None => self.inner.write().gc(),
        }
    }

    async fn refcount(&self, chunk_id: &ChunkId) -> Result<u64, ChunkError> {
        self.inner.read().refcount(chunk_id)
    }

    async fn storage_stats(&self) -> crate::store::StorageStats {
        self.inner.read().storage_stats()
    }

    async fn segments_on_devices(&self) -> Vec<crate::store::OnDevice> {
        // Whoever frees a chunk waits for this lock, and everybody else waits for them.
        let parts = self.inner.read().segments();
        let mut all = self.inner.read().on_devices(&[]);
        for some in parts.chunks(SEGMENT_PARTS) {
            let taken = self.inner.read().on_devices(some);
            for (all, some) in all.iter_mut().zip(taken) {
                all.taken += some.taken;
            }
            tokio::task::yield_now().await;
        }
        all
    }

    async fn list_chunk_ids(&self) -> Vec<ChunkId> {
        self.inner.read().list_chunk_ids()
    }

    async fn write_fragment(
        &self,
        index: u32,
        fragment: Envelope,
        pool: &str,
    ) -> Result<(), ChunkError> {
        // GH #137: `&self` on the inner store → read lock here.
        let chunk_id = fragment.chunk_id;
        self.storing(&chunk_id, |s| s.write_fragment(index, fragment, pool))
    }

    async fn read_fragment(
        &self,
        chunk_id: &ChunkId,
        index: u32,
        set: Option<FragmentSet>,
    ) -> Result<Envelope, ChunkError> {
        self.inner.read().read_fragment(chunk_id, index, set)
    }

    async fn keep_durably(
        &self,
        index: u32,
        part: Envelope,
        pool: &str,
        digest: [u8; 32],
    ) -> Result<(), ChunkError> {
        let (inner, dying) = (self.inner(), self.dying.clone());
        let pool = pool.to_owned();
        // It waits for the disk.
        let kept = tokio::task::spawn_blocking(move || {
            let chunk_id = part.chunk_id;
            // As in [`Self::has`].
            let relied_on = || {
                if let Some(dying) = &dying {
                    dying.renew(&chunk_id);
                }
            };
            T::keep_durably(&inner, index, part, &pool, digest, &relied_on)
        });
        kept.await.map_err(|e| ChunkError::Io(e.to_string()))?
    }

    async fn drop_older(
        &self,
        chunk_id: &ChunkId,
        index: u32,
        kept: FragmentSet,
        up_to: u64,
    ) -> Result<bool, ChunkError> {
        // The content stays, so no hold covers what goes (ADR-003 Rev 3).
        self.fenced(Cover::Nothing, chunk_id, |inner| {
            inner.drop_older(chunk_id, index, kept, up_to)
        })
    }

    async fn delete_fragment(
        &self,
        chunk_id: &ChunkId,
        fragment_index: u32,
    ) -> Result<bool, ChunkError> {
        self.fenced(Cover::Holds, chunk_id, |inner| {
            inner.delete_fragment(chunk_id, fragment_index)
        })
    }

    async fn delete_chunk_force(&self, chunk_id: &ChunkId) -> Result<bool, ChunkError> {
        // Review of the I-C2b build (M1): the test-knob force delete is a
        // reclaim too, and is fenced like the rest.
        self.fenced(Cover::Holds, chunk_id, |inner| {
            inner.delete_chunk_force(chunk_id)
        })
    }

    async fn list_fragments(&self, chunk_id: &ChunkId) -> Vec<u32> {
        self.inner.read().list_fragments(chunk_id)
    }

    async fn holds_fragment(&self, chunk_id: &ChunkId, fragment_index: u32) -> bool {
        self.has(chunk_id, |s| s.holds_fragment(chunk_id, fragment_index))
    }

    async fn fragment_sets(&self, chunk_id: &ChunkId, index: u32) -> Vec<StoredSet> {
        let mut sets = Vec::new();
        self.has(chunk_id, |s| {
            sets = s.fragment_sets(chunk_id, index);
            !sets.is_empty()
        });
        sets
    }

    async fn epochs_seen(&self, chunk_id: &ChunkId) -> std::collections::BTreeSet<u64> {
        let store = self.inner.read();
        let parts = store.list_fragments(chunk_id).into_iter();
        let sets = parts
            .chain([crate::WHOLE_COPY])
            .flat_map(|index| store.fragment_sets(chunk_id, index));
        sets.map(|set| set.epoch).collect()
    }

    async fn sealed_under(&self, up_to: u64) -> Result<crate::SealedUnder, ChunkError> {
        // It goes through all records.
        let inner = self.inner();
        let found = tokio::task::spawn_blocking(move || inner.read().sealed_under(up_to)).await;
        found.map_err(|e| ChunkError::Io(e.to_string()))?
    }

    async fn free_dying(
        &self,
        cover: Cover,
        chunk_id: &ChunkId,
        then: std::time::Instant,
    ) -> Result<Option<bool>, ChunkError> {
        self.free_if(cover, chunk_id, |dying| dying.is_due(chunk_id, then))
    }

    async fn free_orphan(
        &self,
        chunk_id: &ChunkId,
        then: std::time::Instant,
        ttl: std::time::Duration,
    ) -> Result<Option<bool>, ChunkError> {
        self.free_if(Cover::Holds, chunk_id, |dying| {
            dying.is_due(chunk_id, then) && dying.is_unnamed_for(chunk_id, ttl)
        })
    }

    async fn may_reclaim(&self, cover: Cover) -> bool {
        let fence = self.fence.as_ref();
        fence.is_none_or(|f| f.reclaim_allowed(cover))
    }

    async fn is_held(&self, chunk_id: &ChunkId) -> Held {
        Held::of(self.has(chunk_id, |s| s.refcount(chunk_id).is_ok()))
    }

    async fn snapshot_pools(&self) -> Vec<crate::pool::AffinityPool> {
        self.inner.read().snapshot_pools()
    }

    async fn snapshot_pools_arc(&self) -> std::sync::Arc<Vec<crate::pool::AffinityPool>> {
        self.inner.read().snapshot_pools_arc()
    }

    async fn add_pool(&self, pool: crate::pool::AffinityPool) -> Result<(), String> {
        self.inner.write().add_pool_checked(pool)
    }

    async fn set_pool_durability(
        &self,
        pool_name: &str,
        strategy: crate::pool::DurabilityStrategy,
    ) -> Result<(), String> {
        self.inner.write().set_pool_durability(pool_name, strategy)
    }
}

#[cfg(test)]
mod tests {
    use kiseki_common::ids::ChunkId;
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_crypto::envelope::Envelope;

    use super::{AsyncChunkOps, SyncBridge};
    use crate::pool::{AffinityPool, DeviceClass, DurabilityStrategy};
    use crate::store::{ChunkOps, ChunkStore};

    fn make_envelope(seed: u8) -> Envelope {
        Envelope {
            chunk_id: ChunkId([seed; 32]),
            ciphertext: vec![seed; 64],
            auth_tag: [0u8; 16],
            nonce: [0u8; 12],
            system_epoch: KeyEpoch(1),
            tenant_epoch: None,
            tenant_wrapped_material: None,
        }
    }

    fn store_with_pool(name: &str) -> ChunkStore {
        let store = ChunkStore::new();
        store.add_pool(AffinityPool {
            name: name.to_owned(),
            device_class: DeviceClass::NvmeSsd,
            durability: DurabilityStrategy::Replication { copies: 1 },
            devices: vec![],
            capacity_bytes: 1 << 30,
            used_bytes: 0,
            requires_migration: false,
            ..Default::default()
        });
        store
    }

    /// The scenarios look at a chunk until it is gone: they must not be why it stays.
    #[tokio::test]
    async fn to_look_at_a_chunk_does_not_keep_it() {
        let grace = std::time::Duration::from_millis(50);
        let id = ChunkId([0xB4; 32]);
        let dying = std::sync::Arc::new(crate::dying::DyingChunks::new(grace));
        let store = SyncBridge::new(store_with_pool("p")).with_dying(dying.clone());
        store
            .write_fragment(2, make_envelope(0xB4), "p")
            .await
            .unwrap();
        dying.mark(id);
        tokio::time::sleep(grace * 2).await;

        assert_eq!(store.epochs_seen(&id).await.len(), 1);
        let now = std::time::Instant::now();
        assert!(dying.is_due(&id, now), "it was only looked at");
        assert_eq!(store.fragment_sets(&id, 2).await.len(), 1);
        assert!(!dying.is_due(&id, now), "somebody relies on it");
    }

    /// A node that stored bytes said that it has them when it answered. Its
    /// grace period begins then, however long the write took.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_slow_write_is_kept_for_a_whole_grace_period() {
        let grace = std::time::Duration::from_millis(200);
        let id = ChunkId([0xB3; 32]);
        for way in 0..3 {
            let dying = std::sync::Arc::new(crate::dying::DyingChunks::new(grace));
            dying.mark(id);
            let store = SyncBridge::new(store_with_pool("p"));
            let bridge = std::sync::Arc::new(store.with_dying(dying.clone()));
            // What the write waits for, as it would for a slow disk.
            let inner = bridge.inner();
            let (held, holds) = std::sync::mpsc::channel();
            let slow = std::thread::spawn(move || {
                let _busy = inner.write();
                held.send(()).unwrap();
                std::thread::sleep(grace * 2);
            });
            holds.recv().unwrap();
            let env = make_envelope(0xB3);
            let stored = match way {
                0 => bridge.write_chunk(env, "p").await.map(|_| ()),
                1 => bridge.register_ec_chunk(&env, "p").await.map(|_| ()),
                _ => bridge.write_fragment(0, env, "p").await,
            };
            // The store in memory has no way 1.
            assert!(stored.is_ok() || way == 1, "way {way}: {stored:?}");
            let answered = std::time::Instant::now();
            slow.join().unwrap();
            assert!(!dying.is_due(&id, answered), "way {way}");
        }
    }

    /// ADR-051 rev 2 Alternative C (D28e): while the fence is closed,
    /// neither reclaim primitive removes data, and once it opens they do.
    #[tokio::test]
    async fn a_closed_reclaim_fence_stops_gc_and_fragment_delete() {
        let fence = std::sync::Arc::new(crate::ReclaimFence::new());
        fence.set_caught_up(true);
        fence.set_held(1);
        let bridge =
            SyncBridge::new(store_with_pool("p")).with_reclaim_fence(std::sync::Arc::clone(&fence));
        let env = make_envelope(0xB1);
        let chunk_id = env.chunk_id;
        bridge.write_chunk(env, "p").await.expect("write");
        bridge
            .decrement_refcount(&chunk_id)
            .await
            .expect("decrement");
        let frag = ChunkId([0xB2; 32]);
        bridge
            .write_fragment(0, make_envelope(0xB2), "p")
            .await
            .expect("write fragment");

        assert_eq!(bridge.gc().await, 0, "gc reclaimed under a hold");
        assert!(bridge.read_chunk(&chunk_id, None).await.is_ok());
        assert!(matches!(
            bridge.delete_fragment(&frag, 0).await,
            Err(crate::ChunkError::RetentionHoldActive(_))
        ));
        assert_eq!(
            bridge.read_fragment(&frag, 0, None).await.expect("kept"),
            make_envelope(0xB2)
        );

        // Caught up but lagging again: still closed.
        fence.set_held(0);
        fence.set_caught_up(false);
        assert_eq!(bridge.gc().await, 0, "gc reclaimed before catch-up");

        fence.set_caught_up(true);
        assert_eq!(bridge.gc().await, 1, "an open fence must let gc reclaim");
        assert!(bridge.delete_fragment(&frag, 0).await.expect("delete"));
    }

    /// Review of the I-C2b build (H1): the fence is consulted per chunk,
    /// so a hold that lands mid-sweep stops the sweep. Here the fence lets
    /// the first chunk go and refuses the rest.
    #[tokio::test]
    async fn a_hold_arriving_mid_sweep_stops_the_sweep() {
        let mut store = store_with_pool("p");
        for b in [0xC1u8, 0xC2, 0xC3] {
            let env = make_envelope(b);
            let id = env.chunk_id;
            store.write_chunk(env, "p").expect("write");
            store.decrement_refcount(&id).expect("decrement");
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
        assert_eq!(freed, 1, "the sweep went on after the fence closed");
        assert_eq!(store.gc(), 2, "the refused chunks are still there");
    }

    /// Re-review of the I-C2b fix (C1): one lock order, store before
    /// gate. A fenced delete waiting for the store lock must not hold the
    /// fence's gate, or a fence writer (`note_appended`, on the control
    /// Raft's append path) parks behind it, and with a GC sweep holding
    /// the store lock the node deadlocks.
    #[test]
    fn a_fence_writer_is_not_blocked_by_a_delete_waiting_for_the_store() {
        let fence = std::sync::Arc::new(crate::ReclaimFence::new());
        let bridge = std::sync::Arc::new(
            SyncBridge::new(store_with_pool("p")).with_reclaim_fence(std::sync::Arc::clone(&fence)),
        );
        fence.set_caught_up(true);
        let inner = bridge.inner();
        let held = inner.write();
        let b = std::sync::Arc::clone(&bridge);
        let deleter = std::thread::spawn(move || {
            let _ = b.fenced(crate::Cover::Holds, &ChunkId([0xE1; 32]), |_| Ok(false));
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        let f = std::sync::Arc::clone(&fence);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            f.note_appended(9);
            let _ = tx.send(());
        });
        let noted = rx.recv_timeout(std::time::Duration::from_secs(3)).is_ok();
        drop(held);
        deleter.join().expect("deleter");
        assert!(
            noted,
            "note_appended parked behind a delete waiting for the store lock"
        );
    }

    /// Review of the I-C2b build (M1): the test-knob force delete is
    /// fenced like every other reclaim.
    #[tokio::test]
    async fn a_closed_reclaim_fence_stops_the_force_delete() {
        let fence = std::sync::Arc::new(crate::ReclaimFence::new());
        fence.set_caught_up(true);
        fence.set_held(1);
        let bridge =
            SyncBridge::new(store_with_pool("p")).with_reclaim_fence(std::sync::Arc::clone(&fence));
        let env = make_envelope(0xD1);
        let chunk_id = env.chunk_id;
        bridge.write_chunk(env, "p").await.expect("write");
        assert!(matches!(
            bridge.delete_chunk_force(&chunk_id).await,
            Err(crate::ChunkError::RetentionHoldActive(_))
        ));
        assert!(bridge.read_chunk(&chunk_id, None).await.is_ok());
        fence.set_held(0);
        assert!(bridge
            .delete_chunk_force(&chunk_id)
            .await
            .expect("force delete"));
    }

    /// `SyncBridge` is a real bridge: writing through the async API
    /// must produce a chunk that the *inner* sync store sees.
    #[tokio::test]
    async fn write_through_async_persists_to_inner_sync_store() {
        let bridge = SyncBridge::new(store_with_pool("p"));
        let env = make_envelope(0xAA);
        let chunk_id = env.chunk_id;

        let stored = bridge.write_chunk(env, "p").await.expect("write succeeds");
        assert!(stored, "first write must report newly stored");

        // Inspect via inner mutex — the sync store must agree.
        let inner = bridge.inner();
        let guard = inner.read();
        assert_eq!(
            guard.refcount(&chunk_id).expect("chunk visible"),
            1,
            "the very same chunk must be visible through the sync API"
        );
    }

    /// Round-trip through async: write then read returns the same bytes.
    #[tokio::test]
    async fn async_write_then_async_read_returns_same_envelope() {
        let bridge = SyncBridge::new(store_with_pool("p"));
        let env = make_envelope(0x42);
        let chunk_id = env.chunk_id;
        let original_bytes = env.ciphertext.clone();

        bridge.write_chunk(env, "p").await.expect("write");
        let got = bridge.read_chunk(&chunk_id, None).await.expect("read");

        assert_eq!(got.chunk_id, chunk_id);
        assert_eq!(got.ciphertext, original_bytes);
    }

    /// Concurrent async callers from multiple tokio tasks must not
    /// deadlock — the whole point of `spawn_blocking` is that the
    /// reactor stays free. This is a smoke test: 16 parallel writes
    /// of distinct chunks must all complete.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_async_callers_do_not_deadlock() {
        use std::sync::Arc;

        let bridge = Arc::new(SyncBridge::new(store_with_pool("p")));
        let mut handles = Vec::new();
        for i in 0..16u8 {
            let bridge = Arc::clone(&bridge);
            handles.push(tokio::spawn(async move {
                bridge
                    .write_chunk(make_envelope(i), "p")
                    .await
                    .expect("write")
            }));
        }
        for h in handles {
            assert!(h.await.expect("task joined"), "16 distinct chunks");
        }
    }

    /// Refcount semantics survive the bridge: two writes of the same
    /// `chunk_id` → first stored=true, second stored=false; refcount=2.
    #[tokio::test]
    async fn dedup_through_bridge_bumps_refcount() {
        let bridge = SyncBridge::new(store_with_pool("p"));
        let env1 = make_envelope(0x77);
        let env2 = make_envelope(0x77); // same seed → same chunk_id
        let chunk_id = env1.chunk_id;

        let first = bridge.write_chunk(env1, "p").await.expect("write1");
        let second = bridge.write_chunk(env2, "p").await.expect("write2");

        assert!(first, "first write is new");
        assert!(!second, "second write is dedup");
        assert_eq!(bridge.refcount(&chunk_id).await.expect("rc"), 2);
    }
}
