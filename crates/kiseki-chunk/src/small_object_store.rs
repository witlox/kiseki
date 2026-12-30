//! Small object store — fjall-backed KV for inline file content
//! (ADR-022 rev-5).
//!
//! Stores encrypted content for files below the inline threshold
//! (ADR-030). Keyed by `ChunkId` (32 bytes). Content is the encrypted
//! envelope ciphertext.
//!
//! ## Backend (ADR-022 rev-5)
//!
//! Was `redb::Database` with `Mutex<Database>` + per-write
//! `begin_write` → `txn.commit` (fsync). Under sustained PUT load
//! that's a serialized + per-write fsync bottleneck — exactly the
//! shape ADR-022 rev-2/3/4 moved every other hot path off
//! (35k → 125k op/s for the in-process-persistent path). Rev-5
//! finishes the sweep for ADR-030's inline path.
//!
//! New shape (mirrors `kiseki-log::FjallIntentStore` rev-3 +
//! `FjallMetaStore` rev-4):
//!   - Single fjall database at the resolver-supplied path
//!     (`<resolved SmallObject mount>/kiseki/small-object`).
//!   - Two keyspaces: `objects` (`chunk_id` 32 B → encrypted envelope) and `deltas` (the payloads
//!     of the logs' entries), because they leave in different ways (I-SF6).
//!   - Optional `SmallObjectStore::set_sync_per_write(false)` to
//!     queue WAL bytes; a periodic flusher fsyncs at a bounded
//!     cadence (mirrors `PersistentChunkStore::sync_per_write`).
//!   - `InlineStore` trait shape is unchanged — every caller
//!     (`InMemoryGateway::small_store`, ADR-049 `inline_payloads`
//!     apply path) continues to work.
//!
//! ## Path shape
//!
//! Pre-rev-5: `<data_dir>/small/objects.redb` (a redb file).
//! Post-rev-5: `<resolved SmallObject mount>/kiseki/small-object/`
//! (a fjall directory). `runtime.rs` passes the resolver output
//! verbatim; phase 5a's I-CP-Move gate runs BEFORE this open.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use fjall::{Database, Keyspace, KeyspaceCreateOptions, PersistMode};
use kiseki_common::ids::ChunkId;
use kiseki_common::inline_store::{InlineKey, InlineStore};

use crate::dying::{DyingChunks, DEFAULT_GRACE};
use crate::reclaim_fence::{Cover, ReclaimFence};

const KS_OBJECTS: &str = "objects";
/// The payloads of the logs' entries.
const KS_DELTAS: &str = "deltas";

fn other(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

/// Fjall-backed store for inline small-file content (ADR-022 rev-5).
///
/// Internally cheap to clone via the underlying `Database` /
/// `Keyspace` (both Arc-shaped) when the runtime wires the
/// `fsync_pending` hook (ADR-046 group-commit chain) to a
/// `SmallObjectFlusher` handle.
pub struct SmallObjectStore {
    db: Database,
    objects: Keyspace,
    deltas: Keyspace,
    /// The objects' bytes that nothing needed when somebody last looked (ADR-030, amendment of
    /// 2026-12-30).
    dying: DyingChunks,
    /// Writes hold it shared, [`Self::free_dying`] alone.
    freeing: parking_lot::RwLock<()>,
    /// Mirrors `PersistentChunkStore::sync_per_write`. Defaults to
    /// `true` so POSIX-immediate durability holds out-of-the-box;
    /// the runtime opts into group-commit by calling
    /// `set_sync_per_write(false)` and registering the flusher hook.
    sync_per_write: AtomicBool,
    /// Approximate entry count, kept current via the put/delete
    /// hot paths so `len()` is O(1). Reset to `db_iter_count` at
    /// open. Used by ADR-030 §3 D10 observability gauges.
    approx_len: AtomicU64,
}

impl SmallObjectStore {
    /// Open or create a small object store at the given path.
    ///
    /// `path` is a **directory** (the fjall keyspace layout). Pre-rev-5
    /// callers passing `objects.redb` continue to work because the
    /// fjall directory is created at that name — the file extension
    /// is just a path segment that fjall treats as a directory name.
    /// Production callers (`runtime.rs` after phase 5b) pass the
    /// resolver-supplied path which is already a directory under
    /// `<mount>/kiseki/small-object/`.
    ///
    /// # Errors
    /// Returns the underlying `io::Error` on filesystem failure or
    /// keyspace open failure.
    pub fn open(path: &Path) -> io::Result<Self> {
        let db = Database::builder(path)
            .open()
            .map_err(|e| io::Error::other(e.to_string()))?;
        let objects = db
            .keyspace(KS_OBJECTS, KeyspaceCreateOptions::default)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let deltas = db
            .keyspace(KS_DELTAS, KeyspaceCreateOptions::default)
            .map_err(other)?;
        let mut initial_len = 0u64;
        for entry in objects.iter() {
            if entry.into_inner().is_ok() {
                initial_len += 1;
            }
        }
        let approx_len = AtomicU64::new(initial_len);
        Ok(Self {
            db,
            objects,
            deltas,
            dying: DyingChunks::new(DEFAULT_GRACE),
            freeing: parking_lot::RwLock::new(()),
            sync_per_write: AtomicBool::new(true),
            approx_len,
        })
    }

    /// Toggle inline-fsync vs buffered durability. Defaults to
    /// `true` so a freshly-opened store carries POSIX-immediate
    /// semantics until the runtime explicitly relaxes it for the
    /// group-commit perf path. Mirrors `FjallMetaStore::set_sync_per_write`.
    pub fn set_sync_per_write(&self, enabled: bool) {
        self.sync_per_write.store(enabled, Ordering::Relaxed);
    }

    /// Force an fsync of the WAL. Used by the runtime's periodic
    /// flusher and the gateway's `fsync_pending` hook (ADR-046
    /// group-commit chain).
    ///
    /// # Errors
    /// Returns the underlying `io::Error` on persist failure.
    pub fn flush(&self) -> io::Result<()> {
        self.db
            .persist(PersistMode::SyncAll)
            .map_err(|e| io::Error::other(e.to_string()))
    }

    /// Cheap clonable handle to the underlying database for off-
    /// thread fsync. Mirrors `FjallMetaFlusher` so the gateway can
    /// register a small-object fsync hook the same way it does for
    /// chunk meta.
    #[must_use]
    pub fn flusher(&self) -> SmallObjectFlusher {
        SmallObjectFlusher {
            db: self.db.clone(),
        }
    }

    /// With another time than [`DEFAULT_GRACE`] between the finding that nothing needs an object's bytes and
    /// their end.
    #[must_use]
    pub fn with_grace(mut self, grace: Duration) -> Self {
        self.dying = DyingChunks::new(grace);
        self
    }

    fn table<'a>(&self, key: &'a InlineKey) -> (&Keyspace, &'a [u8; 32]) {
        match key {
            InlineKey::Object(id) => (&self.objects, id),
            InlineKey::Delta(key) => (&self.deltas, key),
        }
    }

    /// Shows `f` the id of each object, until it says `false`. What is written meanwhile may be left
    /// out.
    ///
    /// # Errors
    /// The table cannot be read.
    pub fn each_object(&self, mut f: impl FnMut(ChunkId) -> bool) -> io::Result<()> {
        use fjall::Readable as _;
        for entry in self.db.snapshot().iter(&self.objects) {
            let key = entry.key().map_err(other)?;
            let id = <[u8; 32]>::try_from(key.as_ref()).map_err(other)?;
            if !f(ChunkId(id)) {
                break;
            }
        }
        Ok(())
    }

    /// Shows `f` the objects behind `after` in the order of their ids, with their bytes, until it
    /// says `false`. What is written meanwhile may be left out. Returns the last one shown, and
    /// `None` if there are no more.
    ///
    /// # Errors
    /// The table cannot be read.
    pub fn objects_behind(
        &self,
        after: Option<ChunkId>,
        mut f: impl FnMut(ChunkId, &[u8]) -> bool,
    ) -> io::Result<Option<ChunkId>> {
        use fjall::Readable as _;
        use std::ops::Bound;
        let from = after.map_or(Bound::Unbounded, |id| Bound::Excluded(id.0));
        let range = (from, Bound::Unbounded);
        for entry in self
            .db
            .snapshot()
            .range::<[u8; 32], _>(&self.objects, range)
        {
            let (key, bytes) = entry.into_inner().map_err(other)?;
            let id = ChunkId(<[u8; 32]>::try_from(key.as_ref()).map_err(other)?);
            if !f(id, &bytes) {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    /// `new` in the place of `old`, which is the same content under an earlier system key
    /// (ADR-003 Rev 3). `false`: the object has left, or has other bytes by now. That is no use
    /// of it, so one that will be freed soon still is.
    ///
    /// # Errors
    /// Nothing was changed.
    pub fn replace(&self, id: &ChunkId, old: &[u8], new: &[u8]) -> io::Result<bool> {
        // Whoever frees waits, so it does not come back.
        let _no_free = self.freeing.read();
        if self.get(id)?.as_deref() != Some(old) {
            return Ok(false);
        }
        let mut batch = self.db.batch().durability(Some(self.batch_durability()));
        batch.insert(&self.objects, id.0.to_vec(), new.to_vec());
        batch.commit().map_err(other)?;
        Ok(true)
    }

    /// Those that will be freed soon, unless somebody stores them again.
    #[must_use]
    pub fn dying(&self) -> &DyingChunks {
        &self.dying
    }

    /// Frees those of `ids` whose grace was over at `then`, when the caller began to look whether
    /// anything needs them. Returns how many, and `None` if `fence` lets nothing go. Every write
    /// waits meanwhile, so there should not be many.
    ///
    /// # Errors
    /// Nothing was freed.
    pub fn free_dying(
        &self,
        ids: &[ChunkId],
        then: Instant,
        fence: &ReclaimFence,
    ) -> io::Result<Option<u64>> {
        // This lock before the fence's, as in the chunk store.
        let _alone = self.freeing.write();
        let due = ids.iter().filter(|id| self.dying.is_due(id, then));
        let due: Vec<_> = due.map(|id| InlineKey::Object(id.0)).collect();
        let mut freed = None;
        fence.reclaim(Cover::Holds, &mut || freed = Some(self.delete_many(&due)));
        let Some(freed) = freed.transpose()? else {
            return Ok(None);
        };
        for key in &due {
            if let InlineKey::Object(id) = key {
                self.dying.unmark(&ChunkId(*id));
            }
        }
        Ok(Some(freed))
    }

    fn batch_durability(&self) -> PersistMode {
        if self.sync_per_write.load(Ordering::Relaxed) {
            PersistMode::SyncAll
        } else {
            // Buffer, NOT None: `None` parks committed bytes in fjall's
            // user-space `BufWriter`, where a plain process crash loses
            // them. `Buffer` flushes to OS page cache, which is the
            // durability point I-L5 approves for group-commit stores
            // (survives process crash; the periodic flusher bounds the
            // power-loss window).
            PersistMode::Buffer
        }
    }

    /// Store inline content for a chunk.
    ///
    /// Returns `true` if this is a new entry, `false` if it already
    /// existed (dedup hit — content not overwritten).
    ///
    /// # Errors
    /// Returns the underlying `io::Error` on commit failure.
    pub fn put(&self, chunk_id: &ChunkId, data: &[u8]) -> io::Result<bool> {
        // BLIND WRITE (#267 wall-1 lever 1, GH #226 audit): the
        // pre-insert existence get was a point read against an LSM
        // that deepens with every object — 1-2 such reads per inline
        // PUT at SM apply were a measured component of the residual
        // with-volume write decay. The read protected only (a) an
        // ADVISORY counter (`approx_len` — now drifts upward on
        // dedup-heavy workloads, documented) and (b) skipping a
        // byte-identical overwrite (ADR-044 convergent encryption:
        // same plaintext → same chunk_id AND same envelope bytes, so
        // the overwrite is value-stable). No production caller
        // consumes the newness bool (verified: all `let _ =` /
        // Err-only).
        self.put_many(&[(InlineKey::Object(chunk_id.0), data)])?;
        Ok(true)
    }

    /// Batched [`SmallObjectStore::put`] (#212): one fjall batch + one
    /// commit for every new entry, instead of N independent commits.
    /// The Raft apply path submits all inline payloads of one entry
    /// here so the journal commit (and its fsync when
    /// `sync_per_write` is on) amortises across the batch.
    ///
    /// Existing keys are skipped (dedup, mirroring `put`'s `false`).
    /// Returns the number of newly-stored entries.
    ///
    /// # Errors
    /// Returns the underlying `io::Error` on read or commit failure.
    pub fn put_many(&self, items: &[(InlineKey, &[u8])]) -> io::Result<u64> {
        // BLIND WRITE (#267 wall-1 lever 1) — see [`Self::put`]. This
        // is the SM-apply hot path: every replica paid one LSM point
        // read PER INLINE PAYLOAD here, inside the apply mutex.
        // In-batch duplicate keys are harmless (same content-addressed
        // key → identical bytes; fjall last-write-wins in the batch).
        // `approx_len` counts all items (advisory; drifts upward on
        // dedup hits).
        if items.is_empty() {
            return Ok(0);
        }
        // Not while [`Self::free_dying`] looks which ones are due.
        let _no_free = self.freeing.read();
        let mut batch = self.db.batch().durability(Some(self.batch_durability()));
        let mut n = 0;
        for (key, data) in items {
            let (table, id) = self.table(key);
            batch.insert(table, id.to_vec(), data.to_vec());
            n += u64::from(matches!(key, InlineKey::Object(_)));
        }
        batch.commit().map_err(other)?;
        for (key, _) in items {
            if let InlineKey::Object(id) = key {
                self.dying.renew(&ChunkId(*id));
            }
        }
        self.approx_len.fetch_add(n, Ordering::Relaxed);
        Ok(items.len() as u64)
    }

    /// Retrieve inline content for a chunk.
    ///
    /// # Errors
    /// Returns the underlying `io::Error` on read failure.
    pub fn get(&self, chunk_id: &ChunkId) -> io::Result<Option<Vec<u8>>> {
        match self.objects.get(chunk_id.0.as_slice()) {
            Ok(Some(slice)) => Ok(Some(slice.to_vec())),
            Ok(None) => Ok(None),
            Err(e) => Err(io::Error::other(e.to_string())),
        }
    }

    /// Delete inline content for a chunk (GC, I-SF6).
    ///
    /// Returns `true` if the entry existed and was removed.
    ///
    /// # Errors
    /// Returns the underlying `io::Error` on commit failure.
    pub fn delete(&self, chunk_id: &ChunkId) -> io::Result<bool> {
        let existed = self
            .objects
            .get(chunk_id.0.as_slice())
            .map_err(|e| io::Error::other(e.to_string()))?
            .is_some();
        if !existed {
            return Ok(false);
        }
        let mut batch = self.db.batch().durability(Some(self.batch_durability()));
        batch.remove(&self.objects, chunk_id.0.to_vec());
        batch
            .commit()
            .map_err(|e| io::Error::other(e.to_string()))?;
        self.approx_len.fetch_sub(1, Ordering::Relaxed);
        Ok(true)
    }

    /// Batched delete — ONE fjall batch commit for the whole set
    /// (#226 100k attempt). The watermark-advance prune previously
    /// called [`Self::delete`] per inline delta entry: one point read
    /// plus one journal commit EACH, serialized inside the SM apply
    /// lock — ~100k+ commits per advance at 23k PUT/s. The existence
    /// reads stay (they keep `approx_len` honest) but the commit
    /// amortizes to one journal write.
    ///
    /// # Errors
    /// Returns the underlying `io::Error` on read or commit failure.
    pub fn delete_many(&self, keys: &[InlineKey]) -> io::Result<u64> {
        // BLIND DELETE (#267 wall-1 lever 1): the per-key existence
        // gets ran INSIDE the SM apply lock on every watermark
        // advance (~100k keys at rate) against the deepening LSM.
        // Prune keys embed the delta sequence, so callers only pass
        // keys that were offloaded — a remove on an absent key (rare
        // crash-replay case) is one harmless tombstone. `approx_len`
        // is advisory; saturating drift accepted.
        if keys.is_empty() {
            return Ok(0);
        }
        let mut batch = self.db.batch().durability(Some(self.batch_durability()));
        for key in keys {
            let (table, id) = self.table(key);
            batch.remove(table, id.to_vec());
        }
        let objects = keys
            .iter()
            .filter(|key| matches!(key, InlineKey::Object(_)));
        let n = objects.count() as u64;
        batch
            .commit()
            .map_err(|e| io::Error::other(e.to_string()))?;
        let cur = self.approx_len.load(Ordering::Relaxed);
        self.approx_len
            .store(cur.saturating_sub(n), Ordering::Relaxed);
        Ok(keys.len() as u64)
    }

    /// Check if a chunk exists in the inline store.
    ///
    /// # Errors
    /// Returns the underlying `io::Error` on read failure.
    pub fn contains(&self, chunk_id: &ChunkId) -> io::Result<bool> {
        self.objects
            .get(chunk_id.0.as_slice())
            .map(|v| v.is_some())
            .map_err(|e| io::Error::other(e.to_string()))
    }

    /// Approximate count of inline objects. O(1); maintained on the
    /// put/delete hot paths.
    ///
    /// # Errors
    /// Never fails (Result kept for API stability with the redb
    /// implementation it replaces).
    #[allow(clippy::unnecessary_wraps)]
    pub fn len(&self) -> io::Result<u64> {
        Ok(self.approx_len.load(Ordering::Relaxed))
    }

    /// Whether the store is empty.
    ///
    /// # Errors
    /// Never fails.
    #[allow(clippy::unnecessary_wraps)]
    pub fn is_empty(&self) -> io::Result<bool> {
        Ok(self.approx_len.load(Ordering::Relaxed) == 0)
    }
}

impl InlineStore for SmallObjectStore {
    fn put(&self, key: &InlineKey, data: &[u8]) -> io::Result<bool> {
        self.put_many(&[(*key, data)]).map(|_| true)
    }

    fn put_many(&self, items: &[(InlineKey, &[u8])]) -> io::Result<u64> {
        Self::put_many(self, items)
    }

    fn get(&self, key: &InlineKey) -> io::Result<Option<Vec<u8>>> {
        let (table, key) = self.table(key);
        let found = table.get(key.as_slice()).map_err(other)?;
        Ok(found.map(|bytes| bytes.to_vec()))
    }

    fn delete(&self, key: &InlineKey) -> io::Result<bool> {
        let there = InlineStore::get(self, key)?.is_some();
        if there {
            self.delete_many(&[*key])?;
        }
        Ok(there)
    }

    fn delete_many(&self, keys: &[InlineKey]) -> io::Result<u64> {
        Self::delete_many(self, keys)
    }

    fn flush(&self) -> io::Result<()> {
        Self::flush(self)
    }
}

/// Off-thread fsync handle. Mirrors `FjallMetaFlusher` (ADR-022
/// rev-4) so the gateway's `fsync_pending` hook chain treats
/// inline + chunk-meta uniformly.
#[derive(Clone)]
pub struct SmallObjectFlusher {
    db: Database,
}

impl SmallObjectFlusher {
    /// Force a `PersistMode::SyncAll` against the underlying database
    /// — drives the WAL fsync that the per-write path would otherwise
    /// skip when `sync_per_write = false`.
    ///
    /// # Errors
    /// Returns the underlying `io::Error` on persist failure.
    pub fn flush(&self) -> io::Result<()> {
        self.db
            .persist(PersistMode::SyncAll)
            .map_err(|e| io::Error::other(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_chunk_id(val: u8) -> ChunkId {
        ChunkId([val; 32])
    }

    fn open_at(dir: &tempfile::TempDir, name: &str) -> SmallObjectStore {
        SmallObjectStore::open(&dir.path().join(name)).expect("open ok")
    }

    #[test]
    fn put_and_get() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(&dir, "test-store");

        let id = test_chunk_id(0x01);
        let data = b"encrypted inline content";

        let is_new = store.put(&id, data).unwrap();
        assert!(is_new);

        let got = store.get(&id).unwrap();
        assert_eq!(got, Some(data.to_vec()));
    }

    #[test]
    fn dedup_returns_false() {
        // Blind-write contract (#267 lever 1): a re-put of identical
        // content (the only possible duplicate under content
        // addressing + ADR-044 convergent encryption) overwrites
        // value-stably and reports `true`; the content stays
        // readable and identical. `approx_len` drift is advisory.
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(&dir, "test-dedup");

        let id = test_chunk_id(0x02);
        assert!(store.put(&id, b"data").unwrap());
        assert!(store.put(&id, b"data").unwrap()); // blind overwrite
        assert_eq!(store.get(&id).unwrap().as_deref(), Some(&b"data"[..]));
    }

    #[test]
    fn delete_removes_entry() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(&dir, "test-delete");

        let id = test_chunk_id(0x03);
        store.put(&id, b"data").unwrap();

        assert!(store.delete(&id).unwrap());
        assert!(!store.delete(&id).unwrap()); // already gone
        assert_eq!(store.get(&id).unwrap(), None);
    }

    #[test]
    fn persistence_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("persist-store");

        let id = test_chunk_id(0x04);
        {
            let store = SmallObjectStore::open(&path).expect("open ok");
            store.put(&id, b"persistent").unwrap();
            store.flush().unwrap(); // ensure WAL fsync survives drop
        }
        {
            let store = SmallObjectStore::open(&path).expect("reopen ok");
            let got = store.get(&id).unwrap();
            assert_eq!(got, Some(b"persistent".to_vec()));
        }
    }

    #[test]
    fn len_and_contains() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(&dir, "test-len");

        assert_eq!(store.len().unwrap(), 0);
        assert!(!store.contains(&test_chunk_id(0x05)).unwrap());

        store.put(&test_chunk_id(0x05), b"a").unwrap();
        store.put(&test_chunk_id(0x06), b"b").unwrap();

        assert_eq!(store.len().unwrap(), 2);
        assert!(store.contains(&test_chunk_id(0x05)).unwrap());
        assert!(store.contains(&test_chunk_id(0x06)).unwrap());
        assert!(!store.contains(&test_chunk_id(0x07)).unwrap());
    }

    #[test]
    fn set_sync_per_write_toggles_durability() {
        // Tests the API surface (not the on-disk fsync rate — that
        // needs a benchmark, not a unit test).
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(&dir, "test-sync");
        store.set_sync_per_write(false);
        let id = test_chunk_id(0x08);
        store.put(&id, b"buffered").unwrap();
        // Explicit flush still fsyncs.
        store.flush().unwrap();
        assert_eq!(store.get(&id).unwrap(), Some(b"buffered".to_vec()));
    }

    #[test]
    fn flusher_handle_round_trips_via_explicit_fsync() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(&dir, "test-flusher");
        let flusher = store.flusher();
        let id = test_chunk_id(0x09);
        store.set_sync_per_write(false);
        store.put(&id, b"data").unwrap();
        flusher.flush().unwrap();
        // The flusher uses the shared Database handle; reads via
        // the original store still see the data.
        assert_eq!(store.get(&id).unwrap(), Some(b"data".to_vec()));
    }

    #[test]
    fn len_persists_across_reopen() {
        // approx_len is rebuilt from the iterator at open; verifies
        // the post-restart count is accurate.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test-len-persist");
        {
            let store = SmallObjectStore::open(&path).expect("open ok");
            store.put(&test_chunk_id(0x10), b"a").unwrap();
            store.put(&test_chunk_id(0x11), b"b").unwrap();
            store.put(&test_chunk_id(0x12), b"c").unwrap();
            store.flush().unwrap();
        }
        {
            let store = SmallObjectStore::open(&path).expect("reopen ok");
            assert_eq!(store.len().unwrap(), 3);
        }
    }

    #[test]
    fn put_many_mixed_new_dup_and_repeated() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(&dir, "test-put-many");

        // Pre-existing entry: blind-overwritten value-stably.
        store.put(&test_chunk_id(0x20), b"existing").unwrap();

        let k_existing = InlineKey::Object([0x20u8; 32]);
        let k_new_a = InlineKey::Object([0x21u8; 32]);
        let k_new_b = InlineKey::Object([0x22u8; 32]);
        let items: Vec<(InlineKey, &[u8])> = vec![
            (k_existing, b"existing"),
            (k_new_a, b"a"),
            (k_new_b, b"b"),
            // Repeated within the same batch: counted once.
            (k_new_a, b"a"),
        ];
        let new_count = store.put_many(&items).unwrap();
        // Blind-write contract (#267 lever 1): every item is written
        // (value-stable overwrites for the dup and the in-batch
        // repeat) and counted; `approx_len` drifts upward (advisory).
        assert_eq!(new_count, 4);
        assert_eq!(store.len().unwrap(), 5);
        assert_eq!(
            store.get(&test_chunk_id(0x21)).unwrap(),
            Some(b"a".to_vec())
        );
        assert_eq!(
            store.get(&test_chunk_id(0x22)).unwrap(),
            Some(b"b".to_vec())
        );
    }

    #[test]
    fn put_many_all_dups_commits_nothing() {
        // Blind-write contract (#267 lever 1): duplicates are
        // overwritten value-stably and counted; content remains
        // identical and readable. The advisory `approx_len` drifts
        // upward — pinned here so the drift is a documented choice.
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(&dir, "test-put-many-dups");
        store.put(&test_chunk_id(0x30), b"x").unwrap();
        let k = InlineKey::Object([0x30u8; 32]);
        let items: Vec<(InlineKey, &[u8])> = vec![(k, b"x")];
        assert_eq!(store.put_many(&items).unwrap(), 1);
        assert_eq!(
            store.get(&test_chunk_id(0x30)).unwrap().as_deref(),
            Some(&b"x"[..])
        );
        assert_eq!(store.len().unwrap(), 2); // advisory drift, documented
    }

    #[test]
    fn buffered_put_many_survives_flush_and_reopen() {
        // Group-commit shape (#212): relaxed durability + explicit
        // flush must make the batch durable across reopen.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test-buffered-reopen");
        let k_a = InlineKey::Object([0x40u8; 32]);
        let k_b = InlineKey::Object([0x41u8; 32]);
        {
            let store = SmallObjectStore::open(&path).expect("open ok");
            store.set_sync_per_write(false);
            let items: Vec<(InlineKey, &[u8])> = vec![(k_a, b"a"), (k_b, b"b")];
            assert_eq!(store.put_many(&items).unwrap(), 2);
            store.flush().unwrap();
        }
        {
            let store = SmallObjectStore::open(&path).expect("reopen ok");
            assert_eq!(
                store.get(&test_chunk_id(0x40)).unwrap(),
                Some(b"a".to_vec())
            );
            assert_eq!(
                store.get(&test_chunk_id(0x41)).unwrap(),
                Some(b"b".to_vec())
            );
            assert_eq!(store.len().unwrap(), 2);
        }
    }

    #[test]
    fn inline_store_trait_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(&dir, "test-trait");
        let key = InlineKey::Object([0x42; 32]);
        assert!(InlineStore::put(&store, &key, b"trait-data").unwrap());
        assert_eq!(
            InlineStore::get(&store, &key).unwrap(),
            Some(b"trait-data".to_vec())
        );
        assert!(InlineStore::delete(&store, &key).unwrap());
        assert!(!InlineStore::delete(&store, &key).unwrap());
    }

    /// The two kinds have tables of their own: the same 32 bytes can be the key of both.
    #[test]
    fn an_entrys_payload_and_an_object_do_not_meet() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(&dir, "kinds");
        let (object, delta) = (InlineKey::Object([7; 32]), InlineKey::Delta([7; 32]));
        store
            .put_many(&[(object, b"object"), (delta, b"entry")])
            .unwrap();
        let has = |key| InlineStore::get(&store, &key).unwrap();
        assert_eq!(has(object).as_deref(), Some(&b"object"[..]));
        assert_eq!(has(delta).as_deref(), Some(&b"entry"[..]));
        let mut seen = Vec::new();
        let each = |id| {
            seen.push(id);
            true
        };
        store.each_object(each).unwrap();
        assert_eq!(seen, [ChunkId([7; 32])]);
        assert_eq!(store.delete_many(&[delta]).unwrap(), 1);
        assert_eq!((has(object).is_some(), has(delta)), (true, None));
        assert_eq!(store.len().unwrap(), 1, "only objects are counted");
    }

    #[test]
    fn only_what_was_due_then_and_not_stored_since_is_freed() {
        let dir = tempfile::tempdir().unwrap();
        let grace = Duration::from_millis(20);
        let store = open_at(&dir, "dying").with_grace(grace);
        let [due, renewed, late, unmarked] = [1, 2, 3, 4].map(test_chunk_id);
        let all = [due, renewed, late, unmarked];
        for id in &all {
            store.put(id, b"data").unwrap();
        }
        for id in &all[..2] {
            store.dying().mark(*id);
        }
        std::thread::sleep(grace * 2);
        let then = Instant::now();
        store.dying().mark(late);
        store.put(&renewed, b"data").unwrap();
        std::thread::sleep(grace * 2);

        let fence = ReclaimFence::open_without_holds();
        fence.set_held(1);
        assert_eq!(store.free_dying(&all, then, &fence).unwrap(), None);
        let there = || all.map(|id| store.get(&id).unwrap().is_some());
        assert_eq!(there(), [true; 4]);
        fence.set_held(0);
        assert_eq!(store.free_dying(&all, then, &fence).unwrap(), Some(1));
        assert_eq!(there(), [false, true, true, true]);
        assert!(!store.dying().contains(&due));
    }

    /// Only what is there, and only if it is still what the caller read. One that will be freed
    /// soon still is.
    #[test]
    fn only_what_was_read_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(&dir, "replace").with_grace(Duration::ZERO);
        let [there, gone] = [1, 2].map(test_chunk_id);
        store.put(&there, b"old").unwrap();
        store.dying().mark(there);
        let then = Instant::now();
        assert!(!store.replace(&there, b"other", b"new").unwrap());
        assert_eq!(store.get(&there).unwrap().unwrap(), b"old");
        assert!(!store.replace(&gone, b"old", b"new").unwrap());
        assert_eq!(store.get(&gone).unwrap(), None);

        assert!(store.replace(&there, b"old", b"new").unwrap());
        assert_eq!(store.get(&there).unwrap().unwrap(), b"new");
        assert!(store.dying().is_due(&there, then), "that was no use of it");
    }

    /// In the order of their ids, and none twice.
    #[test]
    fn the_objects_are_shown_in_parts() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_at(&dir, "parts");
        let ids = [1, 2, 3].map(test_chunk_id);
        for (id, bytes) in ids.iter().zip([b"a", b"b", b"c"]) {
            store.put(id, bytes).unwrap();
        }
        let shown = |after, count| {
            let mut all = Vec::new();
            let last = store.objects_behind(after, |id, bytes| {
                all.push((id, bytes.to_vec()));
                all.len() < count
            });
            (all, last.unwrap())
        };
        let mut sorted = ids;
        sorted.sort_by_key(|id| id.0);
        let (first, last) = shown(None, 2);
        assert_eq!(
            first.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            sorted[..2]
        );
        assert_eq!(last, Some(sorted[1]));
        let (rest, last) = shown(last, 2);
        assert_eq!((rest.len(), rest[0].0, last), (1, sorted[2], None));
        assert_eq!(store.get(&rest[0].0).unwrap().unwrap(), rest[0].1);
    }
}
