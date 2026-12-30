//! Fjall-backed write-through for chunk + fragment metadata
//! (ADR-022 rev-4).
//!
//! Replaces the pre-rev-4 `save_meta` / `save_frag_meta` JSON
//! rewrite-the-world pattern. Every chunk-meta or fragment-meta
//! mutation lands as ONE record write to a fjall keyspace — O(1)
//! per op instead of O(N) in store size.
//!
//! ## Schema
//!
//! Two keyspaces inside one fjall database:
//!
//! - `chunks`    — `chunk_id` (32 B raw) → encoded `ChunkRecord`
//! - `fragments` — `chunk_id || fragment_index_be` (36 B) → encoded
//!   `FragmentRecord`
//!
//! `delete_chunk_force` and other multi-keyspace mutations commit
//! across both in one fjall `WriteBatch`, so cross-keyspace
//! atomicity is preserved (matches the prior JSON pair where both
//! files were rewritten under one chunks-mutex critical section).
//!
//! ## Durability
//!
//! Mirrors `PersistentChunkStore::sync_per_write`:
//!
//! - `sync_per_write = true`  → `WriteBatch.durability(Some(SyncAll))`
//!   (per-write fsync; POSIX-immediate semantics)
//! - `sync_per_write = false` → `WriteBatch.durability(Some(Buffer))`
//!   (with the operating system at commit, so a killed process loses
//!   nothing; the runtime's periodic flush task syncs at a bounded cadence)
//!
//! The gateway's `fsync_pending` hook gets a [`FjallMetaFlusher`]
//! handle clone so explicit `fsync(2)` from FUSE / NFS clients
//! drives a real fjall fsync without contending with concurrent
//! writers.

#![allow(clippy::missing_errors_doc)]

use std::ops::Bound;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use fjall::{Database, Keyspace, KeyspaceCreateOptions, OwnedWriteBatch, PersistMode};
use kiseki_block::{Extent, Place, PlaceState};
use kiseki_common::ids::ChunkId;
use kiseki_common::locks::LockOrDie;

use super::encoding::{
    chunk_key, decode_chunk, decode_fragment, decode_fragment_key, encode_chunk, encode_fragment,
    fragment_key, ChunkRecord, FragmentRecord,
};
use crate::error::ChunkError;
use crate::store::FragmentSet;

const KS_CHUNKS: &str = "chunks";
const KS_FRAGMENTS: &str = "fragments";
const KS_DEVICES: &str = "devices";

/// Fjall-backed meta store.
///
/// Internally cheap to clone (`Database` and `Keyspace` are
/// `Arc`-shaped); same handle is shared between the
/// [`crate::PersistentChunkStore`] write path and the
/// [`FjallMetaFlusher`] used by the gateway's `fsync_pending` hook.
pub struct FjallMetaStore {
    db: Database,
    chunks_ks: Keyspace,
    fragments_ks: Keyspace,
    devices_ks: Keyspace,
    /// Mirrors `PersistentChunkStore::sync_per_write`. Reads
    /// per-write on the commit path, set via
    /// `PersistentChunkStore::set_sync_per_write`.
    sync_per_write: AtomicBool,
    unsynced: Arc<Unsynced>,
}

/// A record, and the places in it that were asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    /// The chunk.
    pub chunk_id: ChunkId,
    /// Which fragment of it, of which set. `None`: the whole copy.
    pub part: Option<(u32, FragmentSet)>,
    /// In the order of the record.
    pub extents: Vec<Extent>,
}

/// The records of a store, of chunks and then of fragments.
pub struct Records {
    chunks_ks: Keyspace,
    fragments_ks: Keyspace,
}

/// How far a walk through [`Records`] has come: the last key that was looked at.
#[derive(Clone, Debug, Default)]
pub struct Walk {
    among_fragments: bool,
    after: Vec<u8>,
}

impl Records {
    /// Goes on with a walk and returns the next records, `most` of them or fewer, that name
    /// a place that `wanted` wants. None: the walk is over. A record that is there during
    /// the whole walk is found, also if it is changed meanwhile.
    ///
    /// # Errors
    /// [`ChunkError::Fjall`] if the database cannot be read, and [`ChunkError::Io`] if a
    /// record cannot.
    pub fn next(
        &self,
        walk: &mut Walk,
        most: usize,
        wanted: impl Fn(&Extent) -> bool,
    ) -> Result<Vec<Named>, ChunkError> {
        let mut found = Vec::new();
        loop {
            let of_fragments = walk.among_fragments;
            let keyspace = if of_fragments {
                &self.fragments_ks
            } else {
                &self.chunks_ks
            };
            // An empty key is before every key.
            let from = (Bound::Excluded(walk.after.clone()), Bound::Unbounded);
            for entry in keyspace.range::<Vec<u8>, _>(from) {
                let (key, value) = entry.into_inner()?;
                walk.after = key.to_vec();
                let mut named = if of_fragments {
                    let record = decode_fragment(value.as_ref())?;
                    Named {
                        chunk_id: ChunkId(record.chunk_id),
                        part: Some((record.fragment_index, record.auth_tag)),
                        extents: vec![record.extent()],
                    }
                } else {
                    let record = decode_chunk(value.as_ref())?;
                    Named {
                        chunk_id: ChunkId(record.chunk_id),
                        part: None,
                        extents: record.extents(),
                    }
                };
                named.extents.retain(&wanted);
                if !named.extents.is_empty() {
                    found.push(named);
                }
                if found.len() >= most {
                    return Ok(found);
                }
            }
            if of_fragments {
                return Ok(found);
            }
            *walk = Walk {
                among_fragments: true,
                after: Vec::new(),
            };
        }
    }
}

/// Whether there is anything to sync. The server asks ten times a second, and
/// a sync of a file that did not change still makes the disk empty its cache.
struct Unsynced {
    /// Changes that are written. The first stands for what a killed server
    /// left in the page cache, so that the first sync after a start runs.
    changes: AtomicU64,
    synced: Mutex<u64>,
}

impl Default for Unsynced {
    fn default() -> Self {
        Self {
            changes: AtomicU64::new(1),
            synced: Mutex::new(0),
        }
    }
}

impl Unsynced {
    /// To be called when the change is written, and before it is acknowledged:
    /// one that is counted first can miss the sync that takes its count.
    fn changed(&self) {
        self.changes.fetch_add(1, Ordering::Release);
    }

    /// Runs `persist`, with a sync unless one that worked began after the last
    /// change. Without one it still runs: a database that failed says so then,
    /// and nothing that depends on it may be called durable. Who comes while it
    /// runs waits, since what it has not synced yet is not durable.
    fn sync(
        &self,
        persist: impl FnOnce(PersistMode) -> Result<(), ChunkError>,
    ) -> Result<(), ChunkError> {
        let mut synced = self.synced.lock().lock_or_die("fjall_meta.synced");
        let changes = self.changes.load(Ordering::Acquire);
        if *synced == changes {
            return persist(PersistMode::Buffer);
        }
        persist(PersistMode::SyncAll)?;
        *synced = changes;
        Ok(())
    }
}

impl FjallMetaStore {
    /// Open or create a fjall database at `path`. The path is a
    /// directory (fjall keyspace layout); pre-rev-4 callers passing
    /// a `*.json` file path migrated to a sibling directory name
    /// without an extension.
    pub fn open(path: &Path) -> Result<Self, ChunkError> {
        let db = Database::builder(path).open()?;
        let chunks_ks = db.keyspace(KS_CHUNKS, KeyspaceCreateOptions::default)?;
        let fragments_ks = db.keyspace(KS_FRAGMENTS, KeyspaceCreateOptions::default)?;
        let devices_ks = db.keyspace(KS_DEVICES, KeyspaceCreateOptions::default)?;
        Ok(Self {
            db,
            chunks_ks,
            fragments_ks,
            devices_ks,
            sync_per_write: AtomicBool::new(true),
            unsynced: Arc::default(),
        })
    }

    /// Toggle inline-fsync vs buffered durability. Defaults to
    /// `true` so a freshly-opened store carries POSIX-immediate
    /// semantics until the runtime explicitly relaxes it (group-
    /// commit mode for the perf path).
    pub fn set_sync_per_write(&self, enabled: bool) {
        self.sync_per_write.store(enabled, Ordering::Relaxed);
    }

    /// Force an fsync of the WAL. Used by the runtime's periodic
    /// flusher and the gateway's `fsync_pending` hook.
    pub fn flush(&self) -> Result<(), ChunkError> {
        self.flusher().flush()
    }

    /// Cheap clonable handle to the underlying database for off-
    /// thread fsync. Matches the
    /// `kiseki_composition::persistent::FjallFlusher` shape so the
    /// gateway can register a chunk-meta fsync hook the same way it
    /// already does for the composition store.
    #[must_use]
    pub fn flusher(&self) -> FjallMetaFlusher {
        FjallMetaFlusher {
            db: self.db.clone(),
            unsynced: Arc::clone(&self.unsynced),
        }
    }

    /// Build a fresh batch with the durability mode the
    /// `sync_per_write` flag dictates.
    ///
    /// `Buffer`, NOT `None`: with `None` the record stays in fjall's own
    /// buffer, and a server that is killed loses chunks it has acknowledged.
    /// The page cache is what I-L5 counts on; the periodic flusher bounds what
    /// a power loss takes.
    fn batch_for_write(&self) -> OwnedWriteBatch {
        let durability = if self.sync_per_write.load(Ordering::Relaxed) {
            PersistMode::SyncAll
        } else {
            PersistMode::Buffer
        };
        self.db.batch().durability(Some(durability))
    }

    fn commit(&self, batch: OwnedWriteBatch) -> Result<(), ChunkError> {
        batch.commit()?;
        self.unsynced.changed();
        Ok(())
    }

    // -- The devices that the records point into ---------------------

    /// The list is only ever added to, so that no record's place moves. It is
    /// on the disk when this returns.
    ///
    /// The state of a device is written only if it is not the usual one. A version that does
    /// not know states refuses such a list: it would put data on the device.
    pub fn put_devices(&self, places: &[Place]) -> Result<(), ChunkError> {
        let mut batch = self.batch_for_write();
        for (n, place) in (0u32..).zip(places) {
            let mut value = place.device_id.to_vec();
            value.extend(place.bytes.to_be_bytes());
            if place.state != PlaceState::Healthy {
                value.push(place.state as u8);
            }
            batch.insert(&self.devices_ks, n.to_be_bytes(), value);
        }
        self.commit(batch)?;
        self.flush()
    }

    /// In the order of their places. Empty if the store has not written any.
    pub fn devices(&self) -> Result<Vec<Place>, ChunkError> {
        let mut places = Vec::new();
        for entry in self.devices_ks.iter() {
            let (_, value) = entry.into_inner()?;
            let split = value.split_first_chunk::<16>();
            let place = split.and_then(|(id, rest)| {
                let (bytes, state) = rest.split_first_chunk::<8>()?;
                let state = match state {
                    [] => PlaceState::Healthy,
                    [code] => PlaceState::from_code(*code)?,
                    _ => return None,
                };
                Some(Place {
                    device_id: *id,
                    bytes: u64::from_be_bytes(*bytes),
                    state,
                })
            });
            places.push(place.ok_or_else(|| ChunkError::Io("device list: unreadable".into()))?);
        }
        Ok(places)
    }

    // -- Chunk-record operations -------------------------------------

    /// Insert or replace a chunk record. Used by every mutating op
    /// on the chunk store path that touches `envelope_meta`
    /// (`write_chunk` new write, increment, decrement, retention
    /// holds, etc.). Caller updates the in-memory cache first; this
    /// is the WAL behind it.
    ///
    /// # Errors
    /// [`ChunkError::Fjall`] if the underlying batch commit fails;
    /// [`ChunkError::Io`] (via [`encode_chunk`]) on encoder fault.
    pub fn put_chunk(&self, record: &ChunkRecord) -> Result<(), ChunkError> {
        let bytes = encode_chunk(record)?;
        let key = chunk_key(&ChunkId(record.chunk_id));
        let mut batch = self.batch_for_write();
        batch.insert(&self.chunks_ks, key.to_vec(), bytes);
        self.commit(batch)
    }

    /// Remove a chunk record. Used by `gc` and `delete_chunk_force`.
    pub fn remove_chunk(&self, id: &ChunkId) -> Result<(), ChunkError> {
        let key = chunk_key(id);
        let mut batch = self.batch_for_write();
        batch.remove(&self.chunks_ks, key.to_vec());
        self.commit(batch)
    }

    /// Drain every persisted chunk record into memory. Called once
    /// from `PersistentChunkStore::open` to seed the in-memory
    /// cache; no callers on the hot path.
    pub fn iter_chunks(&self) -> Result<Vec<ChunkRecord>, ChunkError> {
        let mut out = Vec::new();
        for entry in self.chunks_ks.iter() {
            let (_k, v) = entry.into_inner()?;
            out.push(decode_chunk(v.as_ref())?);
        }
        Ok(out)
    }

    // -- Fragment-record operations ----------------------------------

    /// Insert or replace a fragment record. Used on the EC write
    /// path whenever a `(chunk_id, fragment_index)` tuple lands.
    /// Caller updates the in-memory `fragments` cache first; this
    /// is the WAL behind it.
    ///
    /// # Errors
    /// [`ChunkError::Fjall`] if the underlying batch commit fails;
    /// [`ChunkError::Io`] (via [`encode_fragment`]) on encoder fault.
    pub fn put_fragment(&self, record: &FragmentRecord) -> Result<(), ChunkError> {
        let bytes = encode_fragment(record)?;
        let id = ChunkId(record.chunk_id);
        let key = fragment_key(&id, record.fragment_index, record.auth_tag);
        let mut batch = self.batch_for_write();
        batch.insert(&self.fragments_ks, key.to_vec(), bytes);
        self.commit(batch)
    }

    /// The records as they are stored, to be looked through without any lock.
    pub fn records(&self) -> Records {
        Records {
            chunks_ks: self.chunks_ks.clone(),
            fragments_ks: self.fragments_ks.clone(),
        }
    }

    /// Remove these fragments of a chunk, all or none.
    ///
    /// # Errors
    /// [`ChunkError::Fjall`] if the batch commit fails.
    pub fn remove_fragments(
        &self,
        id: &ChunkId,
        fragments: &[(u32, FragmentSet)],
    ) -> Result<(), ChunkError> {
        let mut batch = self.batch_for_write();
        for &(index, set) in fragments {
            batch.remove(&self.fragments_ks, fragment_key(id, index, set).to_vec());
        }
        self.commit(batch)
    }

    /// Remove the chunk record and these fragments of the chunk, all or none.
    pub fn remove_chunk_and_fragments(
        &self,
        id: &ChunkId,
        fragments: &[(u32, FragmentSet)],
    ) -> Result<(), ChunkError> {
        let mut batch = self.batch_for_write();
        batch.remove(&self.chunks_ks, chunk_key(id).to_vec());
        for &(index, set) in fragments {
            batch.remove(&self.fragments_ks, fragment_key(id, index, set).to_vec());
        }
        self.commit(batch)
    }

    /// Drain every persisted fragment record into memory. Called
    /// once from `PersistentChunkStore::open` to seed the in-memory
    /// `fragments` cache; no callers on the hot path. Validates the
    /// key shape so a corrupted dir surfaces a decode error rather
    /// than loading garbage.
    ///
    /// # Errors
    /// [`ChunkError::Fjall`] on iterator I/O; [`ChunkError::Io`] on
    /// key/payload decode failure.
    pub fn iter_fragments(&self) -> Result<Vec<FragmentRecord>, ChunkError> {
        let mut out = Vec::new();
        for entry in self.fragments_ks.iter() {
            let (k, v) = entry.into_inner()?;
            // Validate the key shape so a corrupted dir doesn't
            // silently load garbage records.
            decode_fragment_key(k.as_ref())?;
            out.push(decode_fragment(v.as_ref())?);
        }
        Ok(out)
    }
}

/// Off-thread fsync handle for the gateway `fsync_pending` hook.
///
/// `Database::clone` is cheap (Arc-shaped). The handle drives a
/// `PersistMode::SyncAll` against the shared database — the same
/// fsync the `sync_per_write=true` write path would have done, but
/// callable from outside the `PersistentChunkStore` mutex chain so
/// FUSE / NFS `fsync(2)` from one thread doesn't queue behind a
/// concurrent `write_chunk` on another.
#[derive(Clone)]
pub struct FjallMetaFlusher {
    db: Database,
    unsynced: Arc<Unsynced>,
}

impl FjallMetaFlusher {
    /// Force a `PersistMode::SyncAll` against the underlying
    /// database — drives the WAL fsync that the per-write path
    /// would otherwise skip when `sync_per_write = false`. If no record
    /// changed since the last one, it only asks whether the database works.
    ///
    /// # Errors
    /// [`ChunkError::Fjall`] if the persist call fails.
    pub fn flush(&self) -> Result<(), ChunkError> {
        self.unsynced.sync(|mode| Ok(self.db.persist(mode)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: u8) -> ChunkRecord {
        ChunkRecord {
            chunk_id: [id; 32],
            refcount: 1,
            retention_holds: Vec::new(),
            pool_name: "default".into(),
            stored_bytes: 4096,
            data_bytes: 4000,
            extent_offset: u64::from(id) * 4096,
            extent_length: 4096,
            extra_extents: Vec::new(),
            nonce: [0; 12],
            auth_tag: [0; 16],
            system_epoch: 1,
            tenant_epoch: None,
            tenant_wrapped_material: None,
        }
    }

    /// How many syncs run, of the two asked for one after the other. A
    /// database that does not work is noticed by both.
    fn syncs(unsynced: &Unsynced, works: bool) -> usize {
        let ran = std::cell::Cell::new(0);
        for _ in 0..2 {
            let result = unsynced.sync(|mode| {
                ran.set(ran.get() + usize::from(mode == PersistMode::SyncAll));
                works
                    .then_some(())
                    .ok_or_else(|| ChunkError::Io("disk".into()))
            });
            assert_eq!(result.is_ok(), works);
        }
        ran.get()
    }

    #[test]
    fn records_are_synced_once_for_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallMetaStore::open(dir.path()).unwrap();
        assert_eq!(syncs(&store.unsynced, false), 2, "a failed one is no sync");
        assert_eq!(syncs(&store.unsynced, true), 1, "the first after a start");
        assert_eq!(syncs(&store.unsynced, true), 0, "nothing changed");
        assert_eq!(syncs(&store.unsynced, false), 0, "and then it failed");

        let id = ChunkId([7; 32]);
        let fragment = FragmentRecord {
            chunk_id: id.0,
            fragment_index: 0,
            extent_offset: 0,
            extent_length: 4096,
            data_bytes: 4000,
            nonce: [1; 12],
            auth_tag: [2; 16],
            system_epoch: 1,
            tenant_epoch: None,
            tenant_wrapped_material: None,
            pool_name: String::new(),
            durable: false,
        };
        let changes: [&dyn Fn() -> Result<(), ChunkError>; 5] = [
            &|| store.put_chunk(&sample(7)),
            &|| store.put_fragment(&fragment),
            &|| store.remove_fragments(&id, &[(0, [2; 16])]),
            &|| store.remove_chunk_and_fragments(&id, &[(0, [2; 16])]),
            &|| store.remove_chunk(&id),
        ];
        for (i, change) in changes.iter().enumerate() {
            change().unwrap();
            assert_eq!(syncs(&store.unsynced, true), 1, "change {i}");
        }
        // The server's flusher counts for the store.
        store.put_chunk(&sample(8)).unwrap();
        store.flusher().flush().unwrap();
        assert_eq!(syncs(&store.unsynced, true), 0);
    }

    /// A change that comes while a sync runs may not be in it.
    #[test]
    fn a_change_during_a_sync_needs_another() {
        let unsynced = Unsynced::default();
        let during = |_| {
            unsynced.changed();
            Ok(())
        };
        unsynced.sync(during).unwrap();
        assert_eq!(syncs(&unsynced, true), 1);
    }

    #[test]
    fn chunk_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallMetaStore::open(&dir.path().join("meta")).unwrap();
        let r = sample(7);
        store.put_chunk(&r).unwrap();
        let back = store.iter_chunks().unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0], r);
    }

    #[test]
    fn chunk_remove() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallMetaStore::open(&dir.path().join("meta")).unwrap();
        let r = sample(11);
        store.put_chunk(&r).unwrap();
        store.remove_chunk(&ChunkId(r.chunk_id)).unwrap();
        assert_eq!(
            store.iter_chunks().unwrap(),
            [] as [crate::persistent::encoding::ChunkRecord; 0]
        );
    }

    #[test]
    fn persistence_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("meta");
        let r = sample(13);
        {
            let store = FjallMetaStore::open(&path).unwrap();
            store.put_chunk(&r).unwrap();
            store.flush().unwrap();
        }
        let store = FjallMetaStore::open(&path).unwrap();
        let back = store.iter_chunks().unwrap();
        assert_eq!(back, vec![r]);
    }

    #[test]
    fn fragment_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallMetaStore::open(&dir.path().join("meta")).unwrap();
        let f = FragmentRecord {
            chunk_id: [0xAA; 32],
            fragment_index: 3,
            extent_offset: 1024,
            extent_length: 256,
            data_bytes: 200,
            nonce: [1; 12],
            auth_tag: [2; 16],
            system_epoch: 7,
            tenant_epoch: Some(3),
            tenant_wrapped_material: Some(vec![4; 8]),
            pool_name: String::new(),
            durable: false,
        };
        store.put_fragment(&f).unwrap();
        let back = store.iter_fragments().unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0], f);
    }

    #[test]
    fn remove_chunk_and_fragments_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallMetaStore::open(&dir.path().join("meta")).unwrap();
        let id = ChunkId([0xCC; 32]);
        let mut record = sample(0xCC);
        record.chunk_id = id.0;
        store.put_chunk(&record).unwrap();
        for idx in 0..4u32 {
            store
                .put_fragment(&FragmentRecord {
                    chunk_id: id.0,
                    fragment_index: idx,
                    extent_offset: u64::from(idx) * 1024,
                    extent_length: 1024,
                    data_bytes: 1000,
                    nonce: [0; 12],
                    auth_tag: [0; 16],
                    system_epoch: 1,
                    tenant_epoch: None,
                    tenant_wrapped_material: None,
                    pool_name: String::new(),
                    durable: false,
                })
                .unwrap();
        }
        store
            .remove_chunk_and_fragments(&id, &[0, 1, 2, 3].map(|i| (i, [0; 16])))
            .unwrap();
        assert_eq!(
            store.iter_chunks().unwrap(),
            [] as [crate::persistent::encoding::ChunkRecord; 0]
        );
        assert_eq!(
            store.iter_fragments().unwrap(),
            [] as [crate::persistent::encoding::FragmentRecord; 0]
        );
    }
}
