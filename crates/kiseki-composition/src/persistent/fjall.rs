//! Fjall-backed `CompositionStorage` (ADR-022 successor for the
//! write-heavy persistent path).
//!
//! Replaces redb on the composition hot path: every PUT lands a
//! composition row + (optionally) a name binding. redb's B-tree
//! commit cost capped at ~18 k op/s on the perf harness; fjall is
//! an LSM (memtable + WAL on the write side, background compaction
//! off the hot path) and is the migration target ADR-022 already
//! names in its "Consequences".
//!
//! ## Schema
//!
//! Four keyspaces (one physical LSM-tree each) inside one fjall
//! database:
//!
//! - `comps`     — `comp_id.0.as_bytes()` → `[version][postcard(Composition)]`
//! - `names`     — 16-byte `ns_id` || 32-byte token → 16-byte `comp_id` ||
//!   sealed name (I-L7: no name is on disk in clear)
//! - `names_rev` — `comp_id.0.as_bytes()` → 16-byte `ns_id` || token
//! - `meta`      — fixed string keys (`last_applied_seq`,
//!   `stuck_state`, `halted`, `schema_version`)
//!
//! Encoding helpers (`encode_composition`, `decode_composition`,
//! `name_key`, `decode_name_key`, `encode_stuck_state`,
//! `decode_stuck_state`) live in `super::encoding` — single source
//! of truth for the on-disk record format so a future backend swap
//! does not re-serialize rows.
//!
//! ## Durability model
//!
//! fjall writes go to the keyspace's memtable + the database's WAL.
//! `PersistMode::Buffer` returns as soon as the WAL bytes are queued
//! (no fsync); the periodic flusher in the runtime drives
//! `PersistMode::SyncAll` at the configured interval (matches the
//! existing `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS` knob — same
//! crash-safety contract as the redb write-behind queue, ADR-040
//! rev-3 wording).
//!
//! Since the LSM amortizes writes through the memtable, this
//! implementation does NOT need a separate write-behind queue
//! layer — the queue's batching role is what fjall does natively.

#![allow(clippy::missing_errors_doc)]

use std::path::Path;
use std::sync::Arc;

use fjall::{Database, Keyspace, KeyspaceCreateOptions, PersistMode};
use kiseki_common::ids::{CompositionId, NamespaceId, NodeId, SequenceNumber, ShardId};
use kiseki_common::time::HybridLogicalClock;
use kiseki_log::intent::PerspectiveSeq;
use kiseki_log::splitting::Born;

use super::counts::{Counts, Tally};
use super::error::PersistentStoreError;
use super::frozen::{Frozen, FrozenFjall};
use super::storage::{
    file_taken, gave_all, given_with, line_up_to, lww_accepts_bind, no_row, note_given,
    of_a_file_system, own_file, renamed, CompositionStorage, FileNow, GivenPart, HydrationBatch,
    NameOp, NamedRows, ShardBase,
};
use crate::composition::Composition;
use crate::namespace::Namespace;
use crate::naming::{NameToken, SealedName};
use crate::rights::JudgedBy;

use super::encoding::{
    decode_composition, decode_name_key, decode_name_row, decode_stuck_state, encode_composition,
    encode_name_row, encode_stuck_state, name_key, NameRow, COMPOSITION_RECORD_SCHEMA_VERSION,
};

// Each fjall keyspace is its own physical LSM-tree (column-family
// equivalent). We split so writes to disjoint axes don't
// share a memtable / flush trigger. KS_NAME_SEQS is the ADR-047
// MF-1 per-name perspective-seq stamp used by the LWW guard at
// hydration apply time.
const KS_COMPS: &str = "comps";
const KS_NAMES: &str = "names";
const KS_NAMES_REV: &str = "names_rev";
const KS_NAME_SEQS: &str = "name_seqs";
/// File → name key, if another than its first object has the name now.
const KS_FILES: &str = "files";
const KS_META: &str = "meta";
/// ADR-040 §D6.2 row attribution, forward: `shard(16) || comp(16)` → empty.
/// Prefix-scanned by shard to export or replace a shard base.
const KS_OWNER: &str = "owner";
/// Row attribution, reverse: `comp(16)` → `shard(16)`.
const KS_OWNER_REV: &str = "owner_rev";
/// The ids of the rows that are marked as replaced (ADR-040 §D12).
const KS_REPLACED: &str = "replaced";
/// Of these the ones that are set aside: `ended_ms(8, BE)` · `comp(16)` (ADR-010, T6).
const KS_KEPT: &str = "kept";

/// Store layout this binary writes and requires. 2 = per-shard row
/// attribution (ADR-040 §D6.2); 3 = names and attributes sealed (I-L7);
/// 4 = a row says whether it is a file, a directory or a symlink (I-V2);
/// 5 = a name row says which file has the name (I-V2); 6 = a row keeps the
/// `hashed_key` of its Create (I-V2).
/// 9 = a row says since when it is over (ADR-010, T5).
/// A store without the stamp is layout 1.
pub const STORE_LAYOUT: u8 = 9;

/// Which numbers a store keeps for each namespace: 2 = the rows and the bytes of small objects too.
const COUNTS: u8 = 2;

fn owner_key(shard: ShardId, id: CompositionId) -> Vec<u8> {
    let mut k = Vec::with_capacity(32);
    k.extend_from_slice(shard.0.as_bytes());
    k.extend_from_slice(id.0.as_bytes());
    k
}

/// Wire size of a stored `PerspectiveSeq` value: `[physical_ms:8 LE]
/// [logical:4 LE][node_id:8 LE]` = 20 bytes. Mirrors the on-the-wire
/// suffix in `composition.rs`.
const NAME_SEQ_VALUE_LEN: usize = 20;

#[must_use]
fn encode_name_seq(seq: PerspectiveSeq) -> [u8; NAME_SEQ_VALUE_LEN] {
    let mut buf = [0u8; NAME_SEQ_VALUE_LEN];
    buf[0..8].copy_from_slice(&seq.0.physical_ms.to_le_bytes());
    buf[8..12].copy_from_slice(&seq.0.logical.to_le_bytes());
    buf[12..20].copy_from_slice(&seq.0.node_id.0.to_le_bytes());
    buf
}

fn decode_name_seq(bytes: &[u8]) -> Result<PerspectiveSeq, PersistentStoreError> {
    if bytes.len() != NAME_SEQ_VALUE_LEN {
        return Err(PersistentStoreError::Decode(format!(
            "name seq value has wrong length: {}",
            bytes.len()
        )));
    }
    let mut phys = [0u8; 8];
    phys.copy_from_slice(&bytes[0..8]);
    let mut logical = [0u8; 4];
    logical.copy_from_slice(&bytes[8..12]);
    let mut node = [0u8; 8];
    node.copy_from_slice(&bytes[12..20]);
    Ok(PerspectiveSeq(HybridLogicalClock {
        physical_ms: u64::from_le_bytes(phys),
        logical: u32::from_le_bytes(logical),
        node_id: NodeId(u64::from_le_bytes(node)),
    }))
}

mod meta_keys {
    use kiseki_common::ids::ShardId;

    pub const SCHEMA_VERSION: &[u8] = b"schema_version";

    /// Store layout stamp (ADR-040 §D6.2); see `STORE_LAYOUT`.
    pub const LAYOUT: &[u8] = b"layout";

    /// Per-shard `last_applied_seq` key: `b"last_applied_seq:" || shard_uuid_bytes`.
    pub fn last_applied_seq(shard_id: ShardId) -> Vec<u8> {
        let prefix = b"last_applied_seq:";
        let mut out = Vec::with_capacity(prefix.len() + 16);
        out.extend_from_slice(prefix);
        out.extend_from_slice(shard_id.0.as_bytes());
        out
    }

    /// `b"given:" || shard_uuid_bytes`.
    pub fn given(shard_id: ShardId) -> Vec<u8> {
        [b"given:".as_slice(), shard_id.0.as_bytes()].concat()
    }

    /// `b"gone:" || shard_uuid_bytes`, see `HydrationBatch::gone`.
    pub fn gone(shard_id: ShardId) -> Vec<u8> {
        [b"gone:".as_slice(), shard_id.0.as_bytes()].concat()
    }

    /// The numbers of [`COUNTED_PREFIX`] have been there from the first row on, all that
    /// [`COUNTS`](super::COUNTS) stands for.
    pub const COUNTS_SINCE: &[u8] = b"counts";

    /// Prefix of what each namespace adds up to.
    pub const COUNTED_PREFIX: &[u8] = b"counted:";

    /// `b"counted:" || namespace_uuid_bytes`.
    pub fn counted(ns: kiseki_common::ids::NamespaceId) -> Vec<u8> {
        [COUNTED_PREFIX, ns.0.as_bytes()].concat()
    }

    /// `b"base_from:" || shard_uuid_bytes`.
    pub fn base_from(shard_id: ShardId) -> Vec<u8> {
        [b"base_from:".as_slice(), shard_id.0.as_bytes()].concat()
    }

    /// Prefix of the namespace records (ADR-040 §D11).
    pub const NAMESPACE_PREFIX: &[u8] = b"namespace:";

    /// Namespace record key: `b"namespace:" || namespace_uuid_bytes`.
    pub fn namespace(id: kiseki_common::ids::NamespaceId) -> Vec<u8> {
        let mut out = NAMESPACE_PREFIX.to_vec();
        out.extend_from_slice(id.0.as_bytes());
        out
    }

    /// Key check of a namespace's names (I-L7): `b"name_check:" || ns`.
    pub fn name_check(id: kiseki_common::ids::NamespaceId) -> Vec<u8> {
        let mut out = b"name_check:".to_vec();
        out.extend_from_slice(id.0.as_bytes());
        out
    }

    /// There if the namespace had a directory: `b"directories:" || ns`.
    pub fn directories(id: kiseki_common::ids::NamespaceId) -> Vec<u8> {
        let mut out = b"directories:".to_vec();
        out.extend_from_slice(id.0.as_bytes());
        out
    }

    /// There if the namespace was used as a file system: `b"as_files:" || ns`.
    pub fn as_files(id: kiseki_common::ids::NamespaceId) -> Vec<u8> {
        let mut out = b"as_files:".to_vec();
        out.extend_from_slice(id.0.as_bytes());
        out
    }

    /// Per-shard `stuck_state` key: `b"stuck_state:" || shard_uuid_bytes`.
    pub fn stuck_state(shard_id: ShardId) -> Vec<u8> {
        let prefix = b"stuck_state:";
        let mut out = Vec::with_capacity(prefix.len() + 16);
        out.extend_from_slice(prefix);
        out.extend_from_slice(shard_id.0.as_bytes());
        out
    }

    /// Per-shard halt-flag key (I-CP5b, issue #87 PR-2):
    /// `b"halted:" || shard_uuid_bytes`. Replaces the pre-PR-2
    /// node-global `b"halted"` single-key. Migration: any stale
    /// global key is ignored on read (the new lookup is by shard
    /// prefix) and overwritten on the next per-shard write.
    pub fn halted(shard_id: ShardId) -> Vec<u8> {
        let prefix = b"halted:";
        let mut out = Vec::with_capacity(prefix.len() + 16);
        out.extend_from_slice(prefix);
        out.extend_from_slice(shard_id.0.as_bytes());
        out
    }
}

/// Group-commit gate for the hydration durability barrier.
///
/// Every hydration tick MUST be durable before its
/// `last_applied_seq` can be reported as a consumer position: the
/// leader's I-L4 watermark round may truncate the Raft log at that
/// position, so a rolled-back seq after a crash would leave a
/// follower asking for deltas that no longer exist (ADR-040 §D5.1).
///
/// But N concurrent ticks do not need N fsyncs. All shards share one
/// `Database`, hence one WAL, and an fsync that *begins after* a
/// commit also makes that commit durable. So a barrier whose bytes
/// were already covered by an in-flight fsync can return without
/// issuing its own. Each caller still returns only once its own
/// bytes are on disk — the contract is unchanged, the syscall count
/// is not.
///
/// Same reasoning as `kiseki-raft`'s `FsyncCoalescer` (#151/W6),
/// applied synchronously because `apply_hydration_batch` is sync.
struct HydrationSyncGate {
    /// Incremented once per committed batch. A caller's ticket is
    /// the value it observes after its own commit.
    committed: std::sync::atomic::AtomicU64,
    /// Highest ticket known durable. Held across the `persist` so
    /// concurrent callers queue behind one fsync rather than issuing
    /// their own; `parking_lot` for the fair-acquisition convention.
    durable: parking_lot::Mutex<u64>,
    /// Counts barriers that actually issued `persist`. `cfg(test)` so
    /// the shipped struct is unchanged.
    #[cfg(test)]
    syncs: std::sync::atomic::AtomicU64,
}

impl HydrationSyncGate {
    fn new() -> Self {
        Self {
            committed: std::sync::atomic::AtomicU64::new(0),
            durable: parking_lot::Mutex::new(0),
            #[cfg(test)]
            syncs: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Make everything committed up to this call durable.
    fn barrier(&self, db: &Database) -> Result<(), PersistentStoreError> {
        use std::sync::atomic::Ordering;
        let ticket = self.committed.fetch_add(1, Ordering::SeqCst) + 1;
        let mut durable = self.durable.lock();
        if *durable >= ticket {
            // An fsync that started after our commit has already
            // completed, so our bytes are on disk.
            return Ok(());
        }
        // Snapshot before the syscall: a commit landing during the
        // fsync is NOT covered and must not be marked durable.
        let covered = self.committed.load(Ordering::SeqCst);
        #[cfg(test)]
        self.syncs.fetch_add(1, Ordering::Relaxed);
        db.persist(PersistMode::SyncAll)?;
        *durable = covered;
        Ok(())
    }
}

/// Fjall-backed implementation of [`CompositionStorage`].
pub struct FjallStorage {
    db: Database,
    comps: Keyspace,
    names: Keyspace,
    names_rev: Keyspace,
    /// ADR-047 MF-1 — per-name `(ns, name) → PerspectiveSeq` stamp.
    /// Separate keyspace so sync-write traffic (which clears the
    /// stamp) and async writes (which set it) stay off the names
    /// memtable's hot path.
    name_seqs: Keyspace,
    files: Keyspace,
    meta: Keyspace,
    owner: Keyspace,
    owner_rev: Keyspace,
    replaced: Keyspace,
    kept: Keyspace,
    /// Held from reading what a `gone` entry has until the batch with more of it is
    /// committed: in a merge two hydrators add to the same one.
    noting_gone: parking_lot::Mutex<()>,
    /// Held from reading the numbers of a namespace until the batch that changes them is
    /// committed: several shards can have rows of it, and each has its own hydrator.
    counting: parking_lot::Mutex<()>,
    /// The same numbers in memory: a quota asks for those of all namespaces of a tenant.
    counted: parking_lot::RwLock<std::collections::HashMap<NamespaceId, Counts>>,
    /// When set, every write commits with `PersistMode::SyncAll`
    /// inline — POSIX-fsync semantics, slow. When unset, writes
    /// commit with `PersistMode::Buffer` (queued, no fsync); the
    /// runtime's periodic flusher calls `flush()` to issue an
    /// explicit fsync at a bounded cadence. Same shape as the
    /// previous redb `eventual_durability` knob.
    sync_per_write: bool,
    /// Perf-gate instrumentation for the rev-2 journal-mutex
    /// invariant (see `gateway_put_costs_one_journal_acquisition`).
    /// `write_ops` counts `persist_after_write` calls — i.e. distinct
    /// journal-mutex acquisitions on a write path; `fsyncs` counts the
    /// ones that actually issued `PersistMode::SyncAll`. `cfg(test)`
    /// so the shipped struct is unchanged.
    #[cfg(test)]
    write_ops: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    fsyncs: std::sync::atomic::AtomicU64,
    /// Group-commit gate for the hydration barrier (see
    /// [`HydrationSyncGate`]).
    hydration_sync: HydrationSyncGate,
}

/// A keyspace as a write batch in progress will leave it: the keys the batch
/// has touched, over the committed ones.
struct StagedKeys<'a> {
    keyspace: &'a Keyspace,
    staged: std::collections::HashMap<Vec<u8>, Option<Vec<u8>>>,
}

impl<'a> StagedKeys<'a> {
    fn over(keyspace: &'a Keyspace) -> Self {
        Self {
            keyspace,
            staged: std::collections::HashMap::new(),
        }
    }

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, PersistentStoreError> {
        match self.staged.get(key) {
            Some(value) => Ok(value.clone()),
            None => Ok(self.keyspace.get(key)?.map(|s| s.to_vec())),
        }
    }

    fn insert(&mut self, wb: &mut fjall::OwnedWriteBatch, key: Vec<u8>, value: Vec<u8>) {
        wb.insert(self.keyspace, key.clone(), value.clone());
        self.staged.insert(key, Some(value));
    }

    fn remove(&mut self, wb: &mut fjall::OwnedWriteBatch, key: Vec<u8>) {
        wb.remove(self.keyspace, key.clone());
        self.staged.insert(key, None);
    }
}

/// The name index as a write batch in progress will leave it. A batch cannot
/// be read back, and one may bind a name twice.
struct StagedNames<'a> {
    rows: StagedKeys<'a>,
    /// Object → name key.
    of: StagedKeys<'a>,
    files: StagedKeys<'a>,
    seqs: StagedKeys<'a>,
}

impl StagedNames<'_> {
    fn row(&self, key: &[u8]) -> Result<Option<NameRow>, PersistentStoreError> {
        self.rows
            .get(key)?
            .map(|row| decode_name_row(&row))
            .transpose()
    }

    /// `id` is new: nothing is read to find out whether it has a name.
    fn is_new(&mut self, id: CompositionId) {
        self.of.staged.insert(id.0.as_bytes().to_vec(), None);
    }

    /// Bind `name` to `id`, by the rules of [`NameOp::Bind`]. Every backend
    /// decides alike, or replicas diverge.
    fn bind(
        &mut self,
        wb: &mut fjall::OwnedWriteBatch,
        ns: NamespaceId,
        name: SealedName,
        id: CompositionId,
        file: CompositionId,
        seq: Option<PerspectiveSeq>,
    ) -> Result<bool, PersistentStoreError> {
        let key = name_key(ns, &name.token);
        if seq.is_some() {
            let stored = self.seqs.get(&key)?;
            let stored = stored.map(|s| decode_name_seq(&s)).transpose()?;
            if !lww_accepts_bind(stored, seq) {
                return Ok(false);
            }
        }
        let there = self.row(&key)?;
        let moved = self.of.get(id.0.as_bytes())?.filter(|old| *old != key);
        let moved_row = match &moved {
            Some(old) => self.row(old)?,
            None => None,
        };
        let held = there.as_ref().map(|row| row.file);
        let file = file_taken(file, moved_row.map(|row| row.file), held);
        if let Some(old) = moved {
            self.rows.remove(wb, old.clone());
            self.seqs.remove(wb, old);
        }
        let sealed = name.sealed;
        self.place(wb, key, there, &NameRow { id, file, sealed }, seq);
        Ok(true)
    }

    /// Write `row`, over the one that is `there`.
    fn place(
        &mut self,
        wb: &mut fjall::OwnedWriteBatch,
        key: Vec<u8>,
        there: Option<NameRow>,
        row: &NameRow,
        seq: Option<PerspectiveSeq>,
    ) {
        let (id, file) = (row.id.0.as_bytes().to_vec(), row.file.0.as_bytes().to_vec());
        if let Some(there) = there {
            if there.id != row.id {
                self.of.remove(wb, there.id.0.as_bytes().to_vec());
            }
            if there.file != row.file || row.file == row.id {
                self.files.remove(wb, there.file.0.as_bytes().to_vec());
            }
        }
        if row.file != row.id {
            self.files.insert(wb, file, key.clone());
        }
        self.of.insert(wb, id, key.clone());
        self.rows.insert(wb, key.clone(), encode_name_row(row));
        match seq {
            Some(s) => self.seqs.insert(wb, key, encode_name_seq(s).to_vec()),
            None => self.seqs.remove(wb, key),
        }
    }

    fn unbind(
        &mut self,
        wb: &mut fjall::OwnedWriteBatch,
        key: Vec<u8>,
    ) -> Result<bool, PersistentStoreError> {
        let row = self.row(&key)?;
        if let Some(row) = &row {
            self.of.remove(wb, row.id.0.as_bytes().to_vec());
            self.files.remove(wb, row.file.0.as_bytes().to_vec());
        }
        self.rows.remove(wb, key.clone());
        self.seqs.remove(wb, key);
        Ok(row.is_some())
    }

    /// Drop the name that `id` holds, if it still holds one.
    fn unbind_object(
        &mut self,
        wb: &mut fjall::OwnedWriteBatch,
        id: CompositionId,
    ) -> Result<(), PersistentStoreError> {
        if let Some(key) = self.of.get(id.0.as_bytes())? {
            self.unbind(wb, key)?;
        }
        Ok(())
    }
}

impl FjallStorage {
    fn staged_names(&self) -> StagedNames<'_> {
        StagedNames {
            rows: StagedKeys::over(&self.names),
            of: StagedKeys::over(&self.names_rev),
            files: StagedKeys::over(&self.files),
            seqs: StagedKeys::over(&self.name_seqs),
        }
    }

    /// Drop the rows of a shard and their names, inside the caller's batch.
    fn drop_rows(
        &self,
        wb: &mut fjall::OwnedWriteBatch,
        tally: &mut Tally,
        names: &mut StagedNames<'_>,
        shard: ShardId,
    ) -> Result<(), PersistentStoreError> {
        for entry in self.owner.prefix(shard.0.as_bytes()) {
            let key = entry.key()?;
            let id = comp_from_bytes(&key[16..])?;
            tally.change(self, id, None)?;
            wb.remove(&self.owner, key.to_vec());
            wb.remove(&self.owner_rev, id.0.as_bytes().to_vec());
            self.unmark(wb, id)?;
            wb.remove(&self.comps, id.0.as_bytes().to_vec());
            names.unbind_object(wb, id)?;
        }
        Ok(())
    }

    /// The row goes, and what says that it is over goes with it, inside the caller's batch.
    fn unmark(
        &self,
        wb: &mut fjall::OwnedWriteBatch,
        id: CompositionId,
    ) -> Result<(), PersistentStoreError> {
        if let Some(row) = self.get(id)?.filter(|row| row.node.replaced_by.is_some()) {
            wb.remove(&self.replaced, id.0.as_bytes().to_vec());
            wb.remove(&self.kept, kept_key(row.node.ended_ms, id));
        }
        Ok(())
    }

    /// What a row that is written says beside itself, inside the caller's batch.
    fn note(&self, wb: &mut fjall::OwnedWriteBatch, comp: &Composition) {
        if of_a_file_system(&comp.node) {
            wb.insert(
                &self.meta,
                meta_keys::as_files(comp.namespace_id),
                Vec::new(),
            );
        }
        if comp.node.is_directory() {
            wb.insert(
                &self.meta,
                meta_keys::directories(comp.namespace_id),
                Vec::new(),
            );
        }
        if comp.node.replaced_by.is_some() {
            wb.insert(&self.replaced, comp.id.0.as_bytes().to_vec(), Vec::new());
        }
    }

    /// Record (or, with `None`, clear) which log shard last wrote `id`,
    /// inside the caller's batch (ADR-040 §D6.2).
    fn attribute(
        &self,
        wb: &mut fjall::OwnedWriteBatch,
        id: CompositionId,
        shard: Option<ShardId>,
    ) -> Result<(), PersistentStoreError> {
        let prev = self.owner_rev.get(id.0.as_bytes())?;
        if let Some(prev) = prev {
            let prev = shard_from_bytes(&prev)?;
            if Some(prev) == shard {
                return Ok(());
            }
            wb.remove(&self.owner, owner_key(prev, id));
        }
        match shard {
            Some(s) => {
                wb.insert(&self.owner, owner_key(s, id), Vec::new());
                wb.insert(
                    &self.owner_rev,
                    id.0.as_bytes().to_vec(),
                    s.0.as_bytes().to_vec(),
                );
            }
            None => wb.remove(&self.owner_rev, id.0.as_bytes().to_vec()),
        }
        Ok(())
    }

    /// Open or create a fjall database at `path`.
    pub fn open(path: &Path) -> Result<Self, PersistentStoreError> {
        let db = Database::builder(path).open()?;
        let comps = db.keyspace(KS_COMPS, KeyspaceCreateOptions::default)?;
        let names = db.keyspace(KS_NAMES, KeyspaceCreateOptions::default)?;
        let names_rev = db.keyspace(KS_NAMES_REV, KeyspaceCreateOptions::default)?;
        let name_seqs = db.keyspace(KS_NAME_SEQS, KeyspaceCreateOptions::default)?;
        let files = db.keyspace(KS_FILES, KeyspaceCreateOptions::default)?;
        let meta = db.keyspace(KS_META, KeyspaceCreateOptions::default)?;
        let owner = db.keyspace(KS_OWNER, KeyspaceCreateOptions::default)?;
        let owner_rev = db.keyspace(KS_OWNER_REV, KeyspaceCreateOptions::default)?;
        let replaced = db.keyspace(KS_REPLACED, KeyspaceCreateOptions::default)?;
        let kept = db.keyspace(KS_KEPT, KeyspaceCreateOptions::default)?;

        // First-open: stamp the schema version. Subsequent opens
        // verify it matches what this binary supports — a future
        // version > supported is fail-closed (operators wipe &
        // re-hydrate from Raft).
        let stamped = meta.get(meta_keys::SCHEMA_VERSION)?;
        if let Some(slice) = stamped {
            let &v = slice
                .first()
                .ok_or_else(|| PersistentStoreError::Decode("schema_version row empty".into()))?;
            if v > COMPOSITION_RECORD_SCHEMA_VERSION {
                return Err(PersistentStoreError::SchemaTooNew {
                    found: v,
                    supported: COMPOSITION_RECORD_SCHEMA_VERSION,
                });
            }
            // Refuse an older layout (D4): before 2, rows have no owner, so
            // a shard base exported from them would be silently
            // incomplete; before 3, names lie in clear (I-L7); before 4,
            // the rows have record version 2, which this binary cannot read;
            // before 5, a name row has no file. A store whose rows this binary
            // cannot decode is refused whatever its layout: else every read
            // would fail one by one.
            let layout = meta
                .get(meta_keys::LAYOUT)?
                .and_then(|l| l.first().copied())
                .unwrap_or(1);
            if layout < STORE_LAYOUT || v < COMPOSITION_RECORD_SCHEMA_VERSION {
                return Err(PersistentStoreError::LayoutTooOld {
                    found: layout,
                    required: STORE_LAYOUT,
                });
            }
        } else {
            meta.insert(
                meta_keys::SCHEMA_VERSION,
                [COMPOSITION_RECORD_SCHEMA_VERSION].as_slice(),
            )?;
            meta.insert(meta_keys::LAYOUT, [STORE_LAYOUT].as_slice())?;
            meta.insert(meta_keys::COUNTS_SINCE, [COUNTS].as_slice())?;
            db.persist(PersistMode::SyncAll)?;
        }

        let mut store = Self {
            db,
            comps,
            names,
            names_rev,
            name_seqs,
            files,
            meta,
            owner,
            owner_rev,
            replaced,
            kept,
            noting_gone: parking_lot::Mutex::new(()),
            counting: parking_lot::Mutex::new(()),
            counted: parking_lot::RwLock::default(),
            sync_per_write: true,
            #[cfg(test)]
            write_ops: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            fsyncs: std::sync::atomic::AtomicU64::new(0),
            hydration_sync: HydrationSyncGate::new(),
        };
        let since = store.meta.get(meta_keys::COUNTS_SINCE)?;
        let counted = numbers(store.meta.prefix(meta_keys::COUNTED_PREFIX)).collect();
        match counted {
            Ok(counted) if since.is_some_and(|v| v.as_ref() == [COUNTS]) => {
                store.counted = parking_lot::RwLock::new(counted);
            }
            // An older version wrote them, or none did.
            Ok(_) | Err(PersistentStoreError::Decode(_)) => store.count_from_nothing()?,
            Err(e) => return Err(e),
        }
        Ok(store)
    }

    /// As [`CompositionStorage::count_anew`] when the store has no numbers that can be read.
    fn count_from_nothing(&self) -> Result<(), PersistentStoreError> {
        let mut wb = self.db.batch();
        for entry in self.meta.prefix(meta_keys::COUNTED_PREFIX) {
            wb.remove(&self.meta, entry.key()?.to_vec());
        }
        // If it ends in the middle, the next open begins again.
        wb.remove(&self.meta, meta_keys::COUNTS_SINCE);
        wb.commit()?;
        self.count_anew(&|| true)?;
        self.meta
            .insert(meta_keys::COUNTS_SINCE, [COUNTS].as_slice())?;
        self.db.persist(PersistMode::SyncAll)?;
        Ok(())
    }

    /// Add `adds` to the numbers of the namespaces, once `wb` is committed: then the caller
    /// calls [`Counting::done`].
    fn add_up(
        &self,
        wb: &mut fjall::OwnedWriteBatch,
        adds: std::collections::HashMap<NamespaceId, Counts>,
    ) -> Result<Counting<'_>, PersistentStoreError> {
        let one_at_a_time = (!adds.is_empty()).then(|| self.counting.lock());
        let mut sums = Vec::with_capacity(adds.len());
        for (ns, more) in adds {
            let sum = self.sum_of(ns).and(more);
            let bytes = postcard::to_stdvec(&sum)?;
            wb.insert(&self.meta, meta_keys::counted(ns), bytes);
            sums.push((ns, sum));
        }
        Ok(Counting {
            sums,
            counted: &self.counted,
            _one_at_a_time: one_at_a_time,
        })
    }

    fn sum_of(&self, ns: NamespaceId) -> Counts {
        self.counted.read().get(&ns).copied().unwrap_or_default()
    }

    /// Configure inline-fsync vs buffered-write durability.
    ///
    /// `true` (default) → every write fsyncs (`PersistMode::SyncAll`).
    /// `false` → writes return after WAL append (`PersistMode::Buffer`);
    /// the runtime is expected to drive a periodic [`Self::flush`]
    /// (default 100 ms) to fsync the WAL.
    #[must_use]
    pub fn with_eventual_durability(mut self, eventual: bool) -> Self {
        self.sync_per_write = !eventual;
        self
    }

    /// Force an fsync of the WAL to disk. Used by the runtime's
    /// periodic flusher and by the gateway's `fsync_pending` hook
    /// (FUSE / NFS `fsync(2)`).
    pub fn flush(&self) -> Result<(), PersistentStoreError> {
        self.db.persist(PersistMode::SyncAll)?;
        Ok(())
    }

    /// Cheap clonable handle to the underlying `Keyspace` for off-
    /// thread fsync. The handle does **not** participate in the
    /// `CompositionStorage` mutex chain, so the runtime's periodic
    /// flusher and the gateway's `fsync_pending` hook can drive a
    /// real fsync without contending with concurrent writers. Same
    /// shape as the previous `RedbFlusher`.
    #[must_use]
    pub fn flusher(&self) -> FjallFlusher {
        FjallFlusher {
            db: self.db.clone(),
        }
    }

    fn persist_after_write(&self) -> Result<(), PersistentStoreError> {
        #[cfg(test)]
        self.write_ops
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if self.sync_per_write {
            // Per-write fsync (POSIX semantics on the eventual-
            // durability=false path).
            #[cfg(test)]
            self.fsyncs
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.db.persist(PersistMode::SyncAll)?;
        }
        // Eventual-durability path: nothing to do here. The WAL
        // bytes are already in the journal from the preceding
        // `WriteBatch::commit`; the runtime's periodic flusher
        // (`KISEKI_COMPOSITION_FLUSH_INTERVAL_MS`) drives the
        // actual fsync, and the gateway's `fsync_pending` hook
        // can force one on demand. A `persist(Buffer)` call here
        // would only re-acquire the journal mutex to enqueue an
        // async fsync request — pure contention with no extra
        // durability.
        Ok(())
    }
}

/// Off-thread fsync handle. Calling [`Self::flush`] issues a
/// `PersistMode::SyncAll` against the shared `Database` — the same
/// fsync the inline write path would have done.
#[derive(Clone)]
pub struct FjallFlusher {
    db: Database,
}

impl FjallFlusher {
    /// Drive an fsync of the WAL. Returns `Ok(())` once the WAL bytes
    /// are durable on disk.
    pub fn flush(&self) -> Result<(), PersistentStoreError> {
        self.db.persist(PersistMode::SyncAll)?;
        Ok(())
    }
}

fn decode_base_from(from: &[u8]) -> Result<SequenceNumber, PersistentStoreError> {
    let from = from.try_into().map(u64::from_le_bytes);
    let bad = |_| PersistentStoreError::Decode("base_from is not 8 bytes".to_owned());
    Ok(SequenceNumber(from.map_err(bad)?))
}

fn decode_last_applied(row: Option<&[u8]>) -> Result<SequenceNumber, PersistentStoreError> {
    let Some(row) = row else {
        return Ok(SequenceNumber(0));
    };
    let bytes = <[u8; 8]>::try_from(row).map_err(|_| {
        let len = row.len();
        PersistentStoreError::Decode(format!("last_applied_seq has wrong length: {len}"))
    })?;
    Ok(SequenceNumber(u64::from_le_bytes(bytes)))
}

/// What a snapshot says of the shards.
pub(super) struct InSnapshot<'a> {
    pub(super) snap: &'a fjall::Snapshot,
    pub(super) meta: &'a fjall::Keyspace,
}

impl super::storage::Instant for InSnapshot<'_> {
    fn applied(
        &self,
        shard: ShardId,
    ) -> Result<(SequenceNumber, Option<SequenceNumber>), PersistentStoreError> {
        use fjall::Readable as _;
        let applied = self
            .snap
            .get(self.meta, meta_keys::last_applied_seq(shard))?;
        let cut = self.snap.get(self.meta, meta_keys::base_from(shard))?;
        let cut = cut.map(|cut| decode_base_from(&cut)).transpose()?;
        Ok((decode_last_applied(applied.as_deref())?, cut))
    }

    fn given(&self, shard: ShardId) -> Result<Vec<GivenPart>, PersistentStoreError> {
        use fjall::Readable as _;
        let given = self.snap.get(self.meta, meta_keys::given(shard))?;
        let given = given.map(|bytes| postcard::from_bytes(&bytes));
        Ok(given.transpose()?.unwrap_or_default())
    }

    fn gone(&self, shard: ShardId) -> Result<JudgedBy, PersistentStoreError> {
        use fjall::Readable as _;
        let gone = self.snap.get(self.meta, meta_keys::gone(shard))?;
        let gone = gone.map(|bytes| postcard::from_bytes(&bytes));
        Ok(gone.transpose()?.unwrap_or_default())
    }
}

/// What a snapshot is read with.
pub(super) struct FrozenKeyspaces {
    pub(super) comps: Keyspace,
    pub(super) names: Keyspace,
    pub(super) names_rev: Keyspace,
    pub(super) meta: Keyspace,
    pub(super) owner_rev: Keyspace,
}

impl CompositionStorage for FjallStorage {
    fn freeze(&self) -> Result<Arc<dyn Frozen>, PersistentStoreError> {
        Ok(Arc::new(FrozenFjall {
            snap: self.db.snapshot(),
            of: FrozenKeyspaces {
                comps: self.comps.clone(),
                names: self.names.clone(),
                names_rev: self.names_rev.clone(),
                meta: self.meta.clone(),
                owner_rev: self.owner_rev.clone(),
            },
        }))
    }

    fn get(&self, id: CompositionId) -> Result<Option<Composition>, PersistentStoreError> {
        match self.comps.get(id.0.as_bytes())? {
            None => Ok(None),
            Some(slice) => Ok(Some(decode_composition(slice.as_ref())?)),
        }
    }

    fn count(&self) -> Result<u64, PersistentStoreError> {
        // fjall's `len()` walks the partition; matches redb's
        // `Table::len()` cost. Acceptable for the operator-only
        // /metrics gauge that calls this.
        Ok(self.comps.len()? as u64)
    }

    fn list_in_namespace(&self, ns: NamespaceId) -> Result<Vec<Composition>, PersistentStoreError> {
        // No secondary index by namespace yet (same as redb impl) —
        // full scan + filter. ADR-040 calls this out as a future
        // optimization; volume is bounded by per-tenant namespace
        // size which is operator-shaped.
        let mut out = Vec::new();
        for entry in self.comps.iter() {
            let (_k, v) = entry.into_inner()?;
            let comp = decode_composition(v.as_ref())?;
            if comp.namespace_id == ns {
                out.push(comp);
            }
        }
        Ok(out)
    }

    fn may_have_directories(&self, ns: NamespaceId) -> Result<bool, PersistentStoreError> {
        Ok(self.meta.contains_key(meta_keys::directories(ns))?)
    }

    fn used_as_files(&self, ns: NamespaceId) -> Result<bool, PersistentStoreError> {
        // The older mark is of stores from before the other one.
        Ok(self.meta.contains_key(meta_keys::as_files(ns))? || self.may_have_directories(ns)?)
    }

    fn counts(&self, ns: NamespaceId) -> Result<Counts, PersistentStoreError> {
        Ok(self.sum_of(ns))
    }

    fn count_anew(
        &self,
        rest: &dyn Fn() -> bool,
    ) -> Result<Vec<(NamespaceId, Counts)>, PersistentStoreError> {
        use fjall::Readable as _;
        // The rows and the numbers are of one instant: what is wrong between them was
        // wrong then, and batches since have added to both alike.
        let snap = self.db.snapshot();
        let mut off: std::collections::HashMap<NamespaceId, Counts> =
            std::collections::HashMap::new();
        let mut noted = std::collections::HashSet::new();
        for (n, entry) in snap.iter(&self.comps).enumerate() {
            let row = decode_composition(&entry.into_inner()?.1)?;
            let sum = off.entry(row.namespace_id).or_default();
            *sum = sum.and(Counts::of(&row));
            // Written before this was noted.
            if of_a_file_system(&row.node) && noted.insert(row.namespace_id) {
                self.meta
                    .insert(meta_keys::as_files(row.namespace_id), Vec::new())?;
            }
            if n % 1000 == 999 && !rest() {
                return Ok(Vec::new());
            }
        }
        for told in numbers(snap.prefix(&self.meta, meta_keys::COUNTED_PREFIX)) {
            let (ns, counted) = told?;
            let sum = off.entry(ns).or_default();
            *sum = sum.less(counted);
        }
        off.retain(|_, sum| !sum.is_nothing());
        let mut wb = self.db.batch();
        let counting = self.add_up(&mut wb, off.clone())?;
        wb.commit()?;
        counting.done();
        self.db.persist(PersistMode::SyncAll)?;
        Ok(off.into_iter().collect())
    }

    fn put(&self, comp: Composition) -> Result<(), PersistentStoreError> {
        let mut wb = self.db.batch();
        let mut tally = Tally::default();
        tally.change(self, comp.id, Some(&comp))?;
        let bytes = encode_composition(&comp)?;
        wb.insert(&self.comps, comp.id.0.as_bytes().to_vec(), bytes);
        let counting = self.add_up(&mut wb, tally.adds())?;
        wb.commit()?;
        counting.done();
        self.persist_after_write()
    }

    fn remove(&self, id: CompositionId) -> Result<bool, PersistentStoreError> {
        // Atomic batch: drop the comp row + cascade-drop the name
        // binding (forward + reverse + seq stamp) so a future
        // PUT-by-name doesn't resolve to a dangling composition_id
        // and the LWW seq state stays consistent with the binding.
        let existed = self.comps.get(id.0.as_bytes())?.is_some();

        let mut batch = self.db.batch();
        let mut tally = Tally::default();
        tally.change(self, id, None)?;
        self.unmark(&mut batch, id)?;
        batch.remove(&self.comps, id.0.as_bytes().to_vec());
        self.staged_names().unbind_object(&mut batch, id)?;
        let counting = self.add_up(&mut batch, tally.adds())?;
        batch.commit()?;
        counting.done();
        self.persist_after_write()?;
        Ok(existed)
    }

    fn name_check(&self, ns: NamespaceId) -> Result<Option<[u8; 32]>, PersistentStoreError> {
        self.meta
            .get(meta_keys::name_check(ns))?
            .map(|v| check_from_bytes(&v))
            .transpose()
    }

    fn name_check_record(
        &self,
        ns: NamespaceId,
        check: [u8; 32],
    ) -> Result<(), PersistentStoreError> {
        self.meta
            .insert(meta_keys::name_check(ns), check.as_slice())?;
        self.persist_after_write()
    }

    fn name_lookup(
        &self,
        ns: NamespaceId,
        name: &NameToken,
    ) -> Result<Option<CompositionId>, PersistentStoreError> {
        let key = name_key(ns, name);
        match self.names.get(&key)? {
            None => Ok(None),
            Some(row) => Ok(Some(decode_name_row(&row)?.id)),
        }
    }

    fn name_for(
        &self,
        id: CompositionId,
    ) -> Result<Option<(NamespaceId, SealedName)>, PersistentStoreError> {
        use fjall::Readable as _;
        // One instant: during a rename it would look as if it had no name.
        let snap = self.db.snapshot();
        let Some(key) = snap.get(&self.names_rev, id.0.as_bytes())? else {
            return Ok(None);
        };
        let (ns, token) = decode_name_key(&key)?;
        let Some(row) = snap.get(&self.names, key.as_ref())? else {
            return Ok(None);
        };
        let sealed = decode_name_row(&row)?.sealed;
        Ok(Some((ns, SealedName { token, sealed })))
    }

    fn file_lookup(&self, file: CompositionId) -> Result<Option<FileNow>, PersistentStoreError> {
        use fjall::Readable as _;
        // One instant: a rename in between would look like the file's end.
        let snap = self.db.snapshot();
        let mut key = snap.get(&self.files, file.0.as_bytes())?;
        if key.is_none() {
            key = snap.get(&self.names_rev, file.0.as_bytes())?;
        }
        let Some(key) = key else { return Ok(None) };
        let Some(row) = snap.get(&self.names, key.as_ref())? else {
            return Ok(None);
        };
        let row = decode_name_row(&row)?;
        if row.file != file {
            return Ok(None);
        }
        let Some(object) = snap.get(&self.comps, row.id.0.as_bytes())? else {
            return Ok(None);
        };
        let (ns, token) = decode_name_key(&key)?;
        let sealed = row.sealed;
        Ok(Some(FileNow {
            ns,
            name: SealedName { token, sealed },
            object: decode_composition(&object)?,
        }))
    }

    fn file_named(
        &self,
        ns: NamespaceId,
        name: &NameToken,
    ) -> Result<Option<(CompositionId, CompositionId)>, PersistentStoreError> {
        let row = self.names.get(name_key(ns, name))?;
        let row = row.map(|row| decode_name_row(&row)).transpose()?;
        Ok(row.map(|row| (row.id, row.file)))
    }

    fn rows_named(
        &self,
        ns: NamespaceId,
        names: &[NameToken],
        seen: &JudgedBy,
        shards: &[ShardId],
    ) -> Result<NamedRows, PersistentStoreError> {
        use fjall::Readable as _;
        let snap = self.db.snapshot();
        let row = |name: &NameToken| {
            let Some(row) = snap.get(&self.names, name_key(ns, name))? else {
                return Ok(None);
            };
            let NameRow { id, file, .. } = decode_name_row(&row)?;
            let object = snap.get(&self.comps, id.0.as_bytes())?.ok_or_else(no_row)?;
            Ok(Some((file, decode_composition(&object)?)))
        };
        let rows = names.iter().map(row);
        let rows = rows.collect::<Result<_, PersistentStoreError>>()?;
        let state = InSnapshot {
            snap: &snap,
            meta: &self.meta,
        };
        NamedRows::of(rows, seen, shards, &state)
    }

    fn rows_wanted(
        &self,
        ns: NamespaceId,
        wanted: &mut dyn FnMut(SealedName) -> bool,
        seen: &JudgedBy,
        shards: &[ShardId],
    ) -> Result<NamedRows, PersistentStoreError> {
        use fjall::Readable as _;
        let snap = self.db.snapshot();
        let mut rows = Vec::new();
        for entry in snap.prefix(&self.names, ns.0.as_bytes()) {
            let (k, v) = entry.into_inner()?;
            let (_, token) = decode_name_key(&k)?;
            let NameRow { id, file, sealed } = decode_name_row(&v)?;
            if wanted(SealedName { token, sealed }) {
                let object = snap.get(&self.comps, id.0.as_bytes())?.ok_or_else(no_row)?;
                rows.push(Some((file, decode_composition(&object)?)));
            }
        }
        let state = InSnapshot {
            snap: &snap,
            meta: &self.meta,
        };
        NamedRows::of(rows, seen, shards, &state)
    }

    fn name_insert(
        &self,
        ns: NamespaceId,
        name: SealedName,
        id: CompositionId,
    ) -> Result<(), PersistentStoreError> {
        // Pre-flight conditional checks are the caller's job.
        //
        // **Cross-surface seq contract (ADR-047 MF-9):** plain
        // `name_insert` is the sync-surface path — clears any
        // stored perspective-seq stamp for this name (so the next
        // async write with `Some(seq)` wins LWW).
        let mut batch = self.db.batch();
        let elsewhere = self.files.contains_key(id.0.as_bytes())?;
        let file = own_file(id, elsewhere);
        self.staged_names()
            .bind(&mut batch, ns, name, id, file, None)?;
        batch.commit()?;
        self.persist_after_write()
    }

    fn name_seq_lookup(
        &self,
        ns: NamespaceId,
        name: &NameToken,
    ) -> Result<Option<PerspectiveSeq>, PersistentStoreError> {
        let key = name_key(ns, name);
        match self.name_seqs.get(&key)? {
            None => Ok(None),
            Some(slice) => Ok(Some(decode_name_seq(slice.as_ref())?)),
        }
    }

    fn name_seq_record(
        &self,
        ns: NamespaceId,
        name: NameToken,
        seq: Option<PerspectiveSeq>,
    ) -> Result<(), PersistentStoreError> {
        let key = name_key(ns, &name);
        let mut batch = self.db.batch();
        match seq {
            Some(s) => batch.insert(&self.name_seqs, key, encode_name_seq(s).to_vec()),
            None => batch.remove(&self.name_seqs, key),
        }
        batch.commit()?;
        self.persist_after_write()
    }

    fn name_remove(&self, ns: NamespaceId, name: &NameToken) -> Result<bool, PersistentStoreError> {
        let key = name_key(ns, name);
        let mut batch = self.db.batch();
        let removed = self.staged_names().unbind(&mut batch, key)?;
        batch.commit()?;
        self.persist_after_write()?;
        Ok(removed)
    }

    fn name_list(
        &self,
        ns: NamespaceId,
    ) -> Result<Vec<(SealedName, CompositionId, CompositionId)>, PersistentStoreError> {
        use fjall::Readable as _;
        // `Keyspace::prefix` reads what is there when it gets to it, so a file
        // renamed meanwhile would be missing, or there twice.
        let snap = self.db.snapshot();
        let mut out = Vec::new();
        for entry in snap.prefix(&self.names, ns.0.as_bytes()) {
            let (k, v) = entry.into_inner()?;
            let (_, token) = decode_name_key(&k)?;
            let NameRow { id, file, sealed } = decode_name_row(&v)?;
            out.push((SealedName { token, sealed }, id, file));
        }
        Ok(out)
    }

    fn last_applied_seq(&self, shard_id: ShardId) -> Result<SequenceNumber, PersistentStoreError> {
        let row = self.meta.get(meta_keys::last_applied_seq(shard_id))?;
        decode_last_applied(row.as_deref())
    }

    fn stuck_state(
        &self,
        shard_id: ShardId,
    ) -> Result<Option<(SequenceNumber, u32)>, PersistentStoreError> {
        match self.meta.get(meta_keys::stuck_state(shard_id))? {
            None => Ok(None),
            Some(slice) => decode_stuck_state(slice.as_ref()),
        }
    }

    fn halted(&self, shard_id: ShardId) -> Result<bool, PersistentStoreError> {
        match self.meta.get(meta_keys::halted(shard_id))? {
            None => Ok(false),
            Some(slice) => Ok(slice.first().is_some_and(|&b| b != 0)),
        }
    }

    fn halted_any(&self) -> Result<bool, PersistentStoreError> {
        // Scan the b"halted:" key-prefix. Sparse — only as many
        // entries as shards that have ever set the flag, so the
        // scan stays bounded.
        for entry in self.meta.prefix(b"halted:") {
            let (_, v) = entry.into_inner()?;
            if v.first().is_some_and(|&b| b != 0) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // One atomic write batch (I-CP1): splitting it would hide what commits
    // together.
    #[allow(clippy::too_many_lines)]
    fn apply_hydration_batch(&self, batch: HydrationBatch) -> Result<(), PersistentStoreError> {
        // One fjall batch covers every mutation in the hydration
        // tick atomically — same I-CP1 contract as redb.
        let mut wb = self.db.batch();
        let mut tally = Tally::default();

        for comp in batch.puts {
            let bytes = encode_composition(&comp)?;
            tally.change(self, comp.id, Some(&comp))?;
            self.note(&mut wb, &comp);
            wb.insert(&self.comps, comp.id.0.as_bytes().to_vec(), bytes);
            self.attribute(&mut wb, comp.id, Some(batch.shard_id))?;
        }
        for id in batch.owned {
            self.attribute(&mut wb, id, Some(batch.shard_id))?;
        }
        let mut names = self.staged_names();
        for id in batch.removes {
            tally.change(self, id, None)?;
            self.attribute(&mut wb, id, None)?;
            self.unmark(&mut wb, id)?;
            wb.remove(&self.comps, id.0.as_bytes().to_vec());
        }
        // The stored seq includes this batch's earlier binds: an older write
        // can follow a newer one in the log (the leader's intent pull), and
        // nothing re-applies a batch.
        for op in batch.name_ops {
            match op {
                NameOp::Bind {
                    ns,
                    name,
                    id,
                    file,
                    seq,
                } => {
                    if !names.bind(&mut wb, ns, name, id, file, seq)? {
                        tracing::debug!(comp_id = %id.0, incoming = ?seq, "name-bind: skipped");
                    }
                }
                NameOp::Unbind(id) => names.unbind_object(&mut wb, id)?,
            }
        }
        for ns in &batch.as_files {
            wb.insert(&self.meta, meta_keys::as_files(*ns), Vec::new());
        }
        let noting = self.note_gone(&mut wb, batch.shard_id, &batch.gone)?;

        // Meta updates ride the same batch so the apply is atomic
        // wrt the rest of the hydration writes (I-CP1).
        wb.insert(
            &self.meta,
            meta_keys::last_applied_seq(batch.shard_id),
            batch.new_last_applied_seq.0.to_le_bytes().to_vec(),
        );
        if let Some(stuck) = batch.stuck_state {
            wb.insert(
                &self.meta,
                meta_keys::stuck_state(batch.shard_id),
                encode_stuck_state(stuck),
            );
        }
        if let Some(halted) = batch.halted {
            wb.insert(
                &self.meta,
                meta_keys::halted(batch.shard_id),
                vec![u8::from(halted)],
            );
        }
        for ns in &batch.namespaces {
            wb.insert(
                &self.meta,
                meta_keys::namespace(ns.id),
                crate::composition::encode_namespace_create_payload(ns),
            );
        }
        let counting = self.add_up(&mut wb, tally.adds())?;
        wb.commit()?;
        counting.done();
        drop(noting);
        // Hydration batch always fsyncs — the durability barrier is
        // load-bearing for `last_applied_seq` correctness on
        // restart. It is NOT gated on `sync_per_write`: a rolled-back
        // seq can outlive an I-L4 log truncation taken against the
        // position it reported (ADR-040 §D5.1).
        //
        // It is, however, group-committed. Every shard's hydrator
        // shares this `Database`, so before 2026-12-14 a tick on each
        // of N shards issued N fsyncs against one WAL and serialised
        // on fjall's journal mutex — measured as the second-largest
        // off-CPU stack in the cluster. The gate collapses concurrent
        // barriers into one syscall without weakening any caller's
        // guarantee.
        self.hydration_sync.barrier(&self.db)?;
        Ok(())
    }

    fn namespaces(&self) -> Result<Vec<Namespace>, PersistentStoreError> {
        let mut out = Vec::new();
        for entry in self.meta.prefix(meta_keys::NAMESPACE_PREFIX) {
            out.push(namespace_from_bytes(&entry.into_inner()?.1)?);
        }
        Ok(out)
    }

    fn given(&self, shard_id: ShardId) -> Result<Vec<GivenPart>, PersistentStoreError> {
        let given = self.meta.get(meta_keys::given(shard_id))?;
        let given = given.map(|bytes| postcard::from_bytes(&bytes));
        Ok(given.transpose()?.unwrap_or_default())
    }

    fn owner_of(&self, id: CompositionId) -> Result<Option<ShardId>, PersistentStoreError> {
        let owner = self.owner_rev.get(id.0.as_bytes())?;
        owner.map(|shard| shard_from_bytes(&shard)).transpose()
    }

    fn replaced(
        &self,
        after: Option<CompositionId>,
        at_most: usize,
    ) -> Result<Vec<CompositionId>, PersistentStoreError> {
        use std::ops::Bound::{Excluded, Unbounded};
        let from = after.map_or(Unbounded, |after| Excluded(after.0.as_bytes().to_vec()));
        let ids = self.replaced.range::<Vec<u8>, _>((from, Unbounded));
        let ids = ids.take(at_most);
        ids.map(|entry| comp_from_bytes(&entry.key()?)).collect()
    }

    fn set_aside(&self, ids: &[CompositionId]) -> Result<(), PersistentStoreError> {
        let mut wb = self.db.batch();
        for id in ids {
            wb.remove(&self.replaced, id.0.as_bytes().to_vec());
            if let Some(row) = self.get(*id)?.filter(|row| row.node.replaced_by.is_some()) {
                wb.insert(&self.kept, kept_key(row.node.ended_ms, *id), Vec::new());
            }
        }
        wb.commit()?;
        Ok(())
    }

    fn aside(
        &self,
        until_ms: u64,
        after: Option<(u64, CompositionId)>,
        at_most: usize,
    ) -> Result<Vec<(u64, CompositionId)>, PersistentStoreError> {
        use std::ops::Bound::{Excluded, Included, Unbounded};
        let from = after.map_or(Unbounded, |(ms, id)| Excluded(kept_key(ms, id)));
        let to = Included(kept_key(until_ms, CompositionId(uuid::Uuid::max())));
        // A range that ends before it begins.
        if after.is_some_and(|(ms, _)| ms > until_ms) {
            return Ok(Vec::new());
        }
        let keys = self.kept.range::<Vec<u8>, _>((from, to)).take(at_most);
        keys.map(|entry| {
            let key = entry.key()?;
            let (ms, id) = key.split_first_chunk().ok_or_else(|| {
                PersistentStoreError::Decode("a key of what is set aside is too short".into())
            })?;
            Ok((u64::from_be_bytes(*ms), comp_from_bytes(id)?))
        })
        .collect()
    }

    fn not_aside(&self, ended_ms: u64, id: CompositionId) -> Result<(), PersistentStoreError> {
        Ok(self.kept.remove(kept_key(ended_ms, id))?)
    }

    fn give_rows(&self, part: &GivenPart) -> Result<(), PersistentStoreError> {
        let mut given = self.given(part.from)?;
        if !note_given(&mut given, *part) {
            return self.hydration_sync.barrier(&self.db);
        }
        let mut wb = self.db.batch();
        let rows = part.at.map(|_| self.owner.prefix(part.from.0.as_bytes()));
        for entry in rows.into_iter().flatten() {
            let id = comp_from_bytes(&entry.key()?[16..])?;
            let Some(row) = self.get(id)? else {
                continue;
            };
            let name = match self.names_rev.get(id.0.as_bytes())? {
                Some(key) => Some(decode_name_key(&key)?.1),
                None => None,
            };
            if let Some((after, goes)) = part.after(&row, name) {
                let bytes = encode_composition(&after)?;
                wb.insert(&self.comps, id.0.as_bytes().to_vec(), bytes);
                if goes {
                    self.attribute(&mut wb, id, Some(part.to))?;
                }
            }
        }
        let key = meta_keys::given(part.from);
        wb.insert(&self.meta, key, postcard::to_stdvec(&given)?);
        let noting = self.note_gone(&mut wb, part.to, &self.gone(part.from)?)?;
        for (shard, to) in part.moves(self.last_applied_seq(part.from)?) {
            let to = to.0.to_le_bytes().to_vec();
            wb.insert(&self.meta, meta_keys::last_applied_seq(shard), to);
            let stuck = encode_stuck_state(None);
            wb.insert(&self.meta, meta_keys::stuck_state(shard), stuck);
            wb.insert(&self.meta, meta_keys::halted(shard), vec![0u8]);
        }
        wb.commit()?;
        drop(noting);
        self.hydration_sync.barrier(&self.db)?;
        Ok(())
    }

    fn export_shard_base(&self, shard_id: ShardId) -> Result<ShardBase, PersistentStoreError> {
        use fjall::Readable as _;
        // One snapshot for every read: the rows and `p` are one instant.
        let snap = self.db.snapshot();
        let last_applied = match snap.get(&self.meta, meta_keys::last_applied_seq(shard_id))? {
            Some(v) => {
                let arr: [u8; 8] = v.as_ref().try_into().map_err(|_| {
                    PersistentStoreError::Decode("last_applied_seq has wrong length".into())
                })?;
                SequenceNumber(u64::from_le_bytes(arr))
            }
            None => SequenceNumber(0),
        };
        let mut compositions = Vec::new();
        let mut names = Vec::new();
        let mut name_checks: Vec<(NamespaceId, [u8; 32])> = Vec::new();
        for entry in snap.prefix(&self.owner, shard_id.0.as_bytes()) {
            let key = entry.key()?;
            let id = comp_from_bytes(&key[16..])?;
            let Some(bytes) = snap.get(&self.comps, id.0.as_bytes())? else {
                continue;
            };
            compositions.push(decode_composition(&bytes)?);
            if let Some(nk) = snap.get(&self.names_rev, id.0.as_bytes())? {
                let (ns, token) = decode_name_key(&nk)?;
                let Some(row) = snap.get(&self.names, nk.as_ref())? else {
                    continue;
                };
                let NameRow { file, sealed, .. } = decode_name_row(&row)?;
                let seq = match snap.get(&self.name_seqs, nk.as_ref())? {
                    Some(v) => Some(decode_name_seq(v.as_ref())?),
                    None => None,
                };
                names.push((ns, SealedName { token, sealed }, id, file, seq));
                if !name_checks.iter().any(|(n, _)| *n == ns) {
                    if let Some(c) = snap.get(&self.meta, meta_keys::name_check(ns))? {
                        name_checks.push((ns, check_from_bytes(&c)?));
                    }
                }
            }
        }
        let mut namespaces = Vec::new();
        for entry in snap.prefix(&self.meta, meta_keys::NAMESPACE_PREFIX) {
            let ns = namespace_from_bytes(&entry.into_inner()?.1)?;
            if ns.shard_id == shard_id {
                namespaces.push(ns);
            }
        }
        Ok(ShardBase {
            shard_id,
            last_applied,
            compositions,
            names,
            name_checks,
            namespaces,
            given: match snap.get(&self.meta, meta_keys::given(shard_id))? {
                Some(given) => postcard::from_bytes(&given)?,
                None => Vec::new(),
            },
            gone: match snap.get(&self.meta, meta_keys::gone(shard_id))? {
                Some(gone) => postcard::from_bytes(&gone)?,
                None => JudgedBy::default(),
            },
        })
    }

    fn base_from(&self, shard_id: ShardId) -> Result<SequenceNumber, PersistentStoreError> {
        let Some(from) = self.meta.get(meta_keys::base_from(shard_id))? else {
            return Ok(SequenceNumber(0));
        };
        decode_base_from(&from)
    }

    fn need_base(
        &self,
        shard_id: ShardId,
        from: SequenceNumber,
    ) -> Result<(), PersistentStoreError> {
        let from = from.max(self.base_from(shard_id)?);
        let mut wb = self.db.batch();
        let key = meta_keys::base_from(shard_id);
        wb.insert(&self.meta, key, from.0.to_le_bytes().to_vec());
        wb.commit()?;
        self.db.persist(PersistMode::SyncAll)?;
        Ok(())
    }

    fn drop_closed(&self, shard_id: ShardId) -> Result<(), PersistentStoreError> {
        if gave_all(&self.given(shard_id)?) {
            return Ok(());
        }
        let mut wb = self.db.batch();
        let mut tally = Tally::default();
        let mut names = self.staged_names();
        self.drop_rows(&mut wb, &mut tally, &mut names, shard_id)?;
        wb.remove(&self.meta, meta_keys::last_applied_seq(shard_id));
        let stuck = encode_stuck_state(None);
        wb.insert(&self.meta, meta_keys::stuck_state(shard_id), stuck);
        wb.insert(&self.meta, meta_keys::halted(shard_id), vec![0u8]);
        let counting = self.add_up(&mut wb, tally.adds())?;
        wb.commit()?;
        counting.done();
        self.db.persist(PersistMode::SyncAll)?;
        Ok(())
    }

    fn install_shard_base(
        &self,
        mut base: ShardBase,
        born: &[Born],
    ) -> Result<(), PersistentStoreError> {
        let shard = base.shard_id;
        if given_with(&self.given(shard)?, &mut base.given) {
            base.compositions.clear();
        }
        let line = line_up_to(base.last_applied, born);
        let merged = line.clone().filter(|b| b.whole);
        let gone: Vec<ShardId> = merged.clone().map(|b| b.of).chain([shard]).collect();
        let mut wb = self.db.batch();
        let mut tally = Tally::default();
        for (ns, check) in &base.name_checks {
            if self.name_check(*ns)?.is_some_and(|c| c != *check) {
                return Err(PersistentStoreError::NameKeyMismatch(*ns));
            }
            wb.insert(&self.meta, meta_keys::name_check(*ns), check.to_vec());
        }
        let mut names = self.staged_names();
        for of in &gone {
            self.drop_rows(&mut wb, &mut tally, &mut names, *of)?;
        }
        let mut installed = std::collections::HashMap::new();
        for comp in &base.compositions {
            if let Some(prev) = self.owner_rev.get(comp.id.0.as_bytes())? {
                if !gone.contains(&shard_from_bytes(&prev)?) {
                    continue;
                }
            }
            self.note(&mut wb, comp);
            tally.change(self, comp.id, Some(comp))?;
            wb.insert(
                &self.comps,
                comp.id.0.as_bytes().to_vec(),
                encode_composition(comp)?,
            );
            wb.insert(&self.owner, owner_key(shard, comp.id), Vec::new());
            wb.insert(
                &self.owner_rev,
                comp.id.0.as_bytes().to_vec(),
                shard.0.as_bytes().to_vec(),
            );
            installed.insert(comp.id, comp);
        }
        for (ns, name, id, file, seq) in base.names {
            if let Some(row) = installed.get(&id) {
                if renamed(row, &name.token) {
                    wb.insert(&self.meta, meta_keys::as_files(ns), Vec::new());
                }
                let key = name_key(ns, &name.token);
                let there = names.row(&key)?;
                let sealed = name.sealed;
                names.place(&mut wb, key, there, &NameRow { id, file, sealed }, seq);
            }
        }
        for ns in &base.namespaces {
            wb.insert(
                &self.meta,
                meta_keys::namespace(ns.id),
                crate::composition::encode_namespace_create_payload(ns),
            );
        }
        wb.insert(
            &self.meta,
            meta_keys::last_applied_seq(shard),
            base.last_applied.0.to_le_bytes().to_vec(),
        );
        wb.insert(
            &self.meta,
            meta_keys::stuck_state(shard),
            encode_stuck_state(None),
        );
        wb.insert(&self.meta, meta_keys::halted(shard), vec![0u8]);
        let given = postcard::to_stdvec(&base.given)?;
        wb.insert(&self.meta, meta_keys::given(shard), given);
        let noting = self.note_gone(&mut wb, shard, &base.gone)?;
        for b in merged {
            let mut given = self.given(b.of)?;
            let part = GivenPart::whole(b.of, shard, b.cut, Some(b.at));
            if note_given(&mut given, part) {
                let given = postcard::to_stdvec(&given)?;
                wb.insert(&self.meta, meta_keys::given(b.of), given);
            }
        }
        for split in line {
            let from = split.cut.max(self.base_from(split.of)?);
            let key = meta_keys::base_from(split.of);
            wb.insert(&self.meta, key, from.0.to_le_bytes().to_vec());
        }
        let counting = self.add_up(&mut wb, tally.adds())?;
        wb.commit()?;
        counting.done();
        drop(noting);
        self.db.persist(PersistMode::SyncAll)?;
        Ok(())
    }

    fn put_with_name(
        &self,
        comp: Composition,
        ns: NamespaceId,
        name: SealedName,
    ) -> Result<(), PersistentStoreError> {
        // One `WriteBatch` covers the composition row and the name binding
        // atomically. Cuts the gateway PUT path's fjall journal-mutex
        // acquisitions from 4 (two `commit` + two `persist`) to 1 — the rev-2
        // hot bottleneck on the in-process-persistent floor.
        let mut batch = self.db.batch();
        let mut tally = Tally::default();
        tally.change(self, comp.id, Some(&comp))?;
        self.note(&mut batch, &comp);
        batch.insert(
            &self.comps,
            comp.id.0.as_bytes().to_vec(),
            encode_composition(&comp)?,
        );
        let mut names = self.staged_names();
        names.is_new(comp.id);
        // Sync surface (gateway create_with_name): clears the
        // perspective-seq stamp (ADR-047 MF-9). Async producers
        // call name_insert_with_seq instead.
        let file = comp.id;
        names.bind(&mut batch, ns, name, comp.id, file, None)?;
        let counting = self.add_up(&mut batch, tally.adds())?;
        batch.commit()?;
        counting.done();
        self.persist_after_write()
    }
}

impl FjallStorage {
    fn gone(&self, shard: ShardId) -> Result<JudgedBy, PersistentStoreError> {
        let gone = self.meta.get(meta_keys::gone(shard))?;
        let gone = gone.map(|bytes| postcard::from_bytes(&bytes));
        Ok(gone.transpose()?.unwrap_or_default())
    }

    /// Add `more` to what the removals of the shard's directories were judged by.
    /// What is returned is kept until `wb` is committed.
    fn note_gone(
        &self,
        wb: &mut fjall::OwnedWriteBatch,
        shard: ShardId,
        more: &JudgedBy,
    ) -> Result<Option<parking_lot::MutexGuard<'_, ()>>, PersistentStoreError> {
        if more.positions().is_empty() {
            return Ok(None);
        }
        let noting = self.noting_gone.lock();
        let mut gone = self.gone(shard)?;
        gone.and(more);
        wb.insert(
            &self.meta,
            meta_keys::gone(shard),
            postcard::to_stdvec(&gone)?,
        );
        Ok(Some(noting))
    }
}

/// Numbers that a batch changes, for as long as it is not committed.
#[must_use]
struct Counting<'a> {
    sums: Vec<(NamespaceId, Counts)>,
    counted: &'a parking_lot::RwLock<std::collections::HashMap<NamespaceId, Counts>>,
    _one_at_a_time: Option<parking_lot::MutexGuard<'a, ()>>,
}

impl Counting<'_> {
    /// The batch is committed.
    fn done(self) {
        if !self.sums.is_empty() {
            self.counted.write().extend(self.sums);
        }
    }
}

/// What the store has under [`meta_keys::COUNTED_PREFIX`].
fn numbers(
    stored: impl Iterator<Item = fjall::Guard>,
) -> impl Iterator<Item = Result<(NamespaceId, Counts), PersistentStoreError>> {
    stored.map(|entry| {
        let (key, counted) = entry.into_inner()?;
        let ns = comp_from_bytes(&key[meta_keys::COUNTED_PREFIX.len()..])?.0;
        Ok((NamespaceId(ns), postcard::from_bytes(&counted)?))
    })
}

fn namespace_from_bytes(b: &[u8]) -> Result<Namespace, PersistentStoreError> {
    crate::composition::decode_namespace_create_payload(b)
        .ok_or_else(|| PersistentStoreError::Decode("undecodable namespace record".into()))
}

fn check_from_bytes(b: &[u8]) -> Result<[u8; 32], PersistentStoreError> {
    b.try_into()
        .map_err(|_| PersistentStoreError::Decode(format!("name check has length {}", b.len())))
}

pub(super) fn shard_from_bytes(b: &[u8]) -> Result<ShardId, PersistentStoreError> {
    let arr: [u8; 16] = b
        .try_into()
        .map_err(|_| PersistentStoreError::Decode(format!("owner value has length {}", b.len())))?;
    Ok(ShardId(uuid::Uuid::from_bytes(arr)))
}

fn kept_key(ended_ms: u64, id: CompositionId) -> Vec<u8> {
    [&ended_ms.to_be_bytes()[..], id.0.as_bytes()].concat()
}

fn comp_from_bytes(b: &[u8]) -> Result<CompositionId, PersistentStoreError> {
    let arr: [u8; 16] = b.try_into().map_err(|_| {
        PersistentStoreError::Decode(format!("composition id has length {}", b.len()))
    })?;
    Ok(CompositionId(uuid::Uuid::from_bytes(arr)))
}

#[cfg(test)]
mod counts_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::naming::testing::{key, sealed, token};
    use kiseki_common::ids::OrgId;

    fn name_binds(
        names: Vec<(NamespaceId, String, CompositionId, Option<PerspectiveSeq>)>,
    ) -> Vec<NameOp> {
        names
            .into_iter()
            .map(|(ns, name, id, seq)| NameOp::Bind {
                file: id,
                ns,
                name: sealed(ns, &name),
                id,
                seq,
            })
            .collect()
    }

    /// Open a throwaway fjall database on REAL disk under `target/`.
    /// Not `/tmp`: tmpfs makes `fsync(2)` free, which would hide the
    /// very cost this gate exists to reduce.
    fn gate_test_db(name: &str) -> (Database, std::path::PathBuf) {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gate-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create gate test dir");
        let db = Database::builder(&dir).open().expect("open fjall db");
        (db, dir)
    }

    /// A batch must leave the name index as its deltas applied one at a time
    /// would, or replicas that poll at different moments disagree. Every
    /// sequence of four changes over two objects and two names: the first
    /// applied on its own, the rest in one batch, on both backends.
    ///
    /// Covers an older write behind a newer one (the leader's pull, I-L2)
    /// and a key deleted and written again.
    #[test]
    fn a_hydration_batch_changes_names_as_its_deltas_would_one_by_one() {
        use crate::persistent::MemoryStorage;

        let seq = |ms: u64| {
            PerspectiveSeq(kiseki_common::time::HybridLogicalClock {
                physical_ms: ms,
                logical: 0,
                node_id: kiseki_common::ids::NodeId(1),
            })
        };
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let apply = |store: &dyn CompositionStorage, ops: Vec<NameOp>| {
            let mut batch = HydrationBatch::advance(shard, SequenceNumber(1));
            batch.name_ops = ops;
            store.apply_hydration_batch(batch).unwrap();
        };

        // Each sequence gets its own namespace and objects, so that one
        // batch, and one fsync, carries all of them.
        let ids = |case: u128| [1, 2].map(|n| CompositionId(uuid::Uuid::from_u128(case * 4 + n)));
        let op = |case: u128, k: usize| {
            let id = ids(case)[k % 2];
            if k >= 12 {
                return NameOp::Unbind(id);
            }
            NameOp::Bind {
                ns: NamespaceId(uuid::Uuid::from_u128(case)),
                name: sealed(
                    NamespaceId(uuid::Uuid::from_u128(case)),
                    ["a", "b"][k / 2 % 2],
                ),
                id,
                file: id,
                seq: [None, Some(seq(5)), Some(seq(10))][k / 4],
            }
        };
        // Objects and names are interchangeable, so the first change always
        // uses the first of each: every fourth kind.
        let cases = 4 * 14usize.pow(3);
        let changes = |case: usize| {
            let kinds = [
                case % 4 * 4,
                case / 4 % 14,
                case / (4 * 14) % 14,
                case / (4 * 14 * 14),
            ];
            kinds.map(|k| op(case as u128, k))
        };

        let dir = tempfile::tempdir().unwrap();
        let fjall = FjallStorage::open(dir.path()).unwrap();
        let memory = MemoryStorage::new();
        let one_by_one = MemoryStorage::new();
        let firsts = || (0..cases).map(|c| changes(c)[0].clone()).collect();
        apply(&fjall, firsts());
        apply(&memory, firsts());
        let rests = || (0..cases).flat_map(|c| changes(c)[1..].to_vec()).collect();
        apply(&fjall, rests());
        apply(&memory, rests());

        for case in 0..cases {
            for change in changes(case) {
                apply(&one_by_one, vec![change]);
            }
            let ns = NamespaceId(uuid::Uuid::from_u128(case as u128));
            let index = |store: &dyn CompositionStorage| {
                (
                    ["a", "b"].map(|n| store.name_lookup(ns, &token(ns, n)).unwrap()),
                    ["a", "b"].map(|n| store.name_seq_lookup(ns, &token(ns, n)).unwrap()),
                    ids(case as u128).map(|id| store.name_for(id).unwrap()),
                )
            };
            let want = index(&one_by_one);
            assert_eq!(index(&fjall), want, "fjall: {:?}", changes(case));
            assert_eq!(index(&memory), want, "memory: {:?}", changes(case));
        }
    }

    /// Sequential barriers are each uncovered, so each must fsync.
    /// This is the guard against the gate "optimising" by skipping a
    /// barrier that nothing else covered.
    #[test]
    fn sequential_barriers_each_fsync() {
        let (db, dir) = gate_test_db("sequential");
        let gate = HydrationSyncGate::new();
        for _ in 0..5 {
            gate.barrier(&db).expect("barrier");
        }
        assert_eq!(
            gate.syncs.load(std::sync::atomic::Ordering::Relaxed),
            5,
            "no concurrency means no coalescing: all 5 must fsync"
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The actual claim: barriers that wait for the same fsync are all covered by
    /// the next one, and every caller still returns Ok (i.e. durable).
    #[test]
    fn concurrent_barriers_coalesce_into_fewer_fsyncs() {
        use std::sync::atomic::Ordering;
        const THREADS: u64 = 16;
        const ROUNDS: u64 = 20;

        let (db, dir) = gate_test_db("concurrent");
        let gate = HydrationSyncGate::new();
        for round in 1..=ROUNDS {
            std::thread::scope(|scope| {
                // As an fsync that is under way does.
                let under_way = gate.durable.lock();
                for _ in 0..THREADS {
                    scope.spawn(|| gate.barrier(&db).expect("barrier must succeed"));
                }
                while gate.committed.load(Ordering::SeqCst) < round * THREADS {
                    std::thread::yield_now();
                }
                drop(under_way);
            });
            assert_eq!(gate.syncs.load(Ordering::Relaxed), round, "one for all");
            assert_eq!(*gate.durable.lock(), round * THREADS);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A commit landing *during* an fsync must not be marked durable
    /// by that fsync — otherwise it could be reported as a consumer
    /// position while still only in the page cache.
    #[test]
    fn a_commit_during_an_fsync_is_not_marked_durable() {
        let gate = HydrationSyncGate::new();
        // Caller A commits and snapshots `covered` = 1.
        gate.committed.store(1, std::sync::atomic::Ordering::SeqCst);
        let covered = gate.committed.load(std::sync::atomic::Ordering::SeqCst);
        // Caller B commits mid-fsync.
        gate.committed.store(2, std::sync::atomic::Ordering::SeqCst);
        // A completes, publishing only what it snapshotted.
        *gate.durable.lock() = covered;
        assert_eq!(
            *gate.durable.lock(),
            1,
            "B's ticket 2 must remain undurable — it landed after the snapshot"
        );
    }

    /// #231 STEP-0 probe: per-delta hydration-apply cost vs batch size
    /// on REAL disk (a dir under the workspace `target/`, NOT /tmp —
    /// /tmp is tmpfs on dev boxes and fsync there is free, which would
    /// hide exactly the barrier this probe exists to measure).
    ///
    /// Decomposes one hydration tick of B modern-shape Create deltas
    /// (payload ≈ 110 B: `comp_id` + ns + size + S3-style name +
    /// perspective-seq) into:
    ///
    /// - stage: `decode_composition_create_payload` + the staged-view
    ///   miss (one fjall point read per delta) + staging map inserts —
    ///   the hydrator's per-delta CPU before the storage call.
    /// - build: `encode_composition` + the 3 LWW/cascade point reads
    ///   per name insert + `WriteBatch` fill.
    /// - commit: fjall `WriteBatch::commit` (journal write, NO fsync).
    /// - fsync: `PersistMode::SyncAll` — the `last_applied` durability
    ///   barrier (load-bearing, must stay per batch).
    ///
    /// plus a cross-check of the real `apply_hydration_batch`
    /// end-to-end on a second store, and the P4 ack-path residual
    /// (`name_lookup` point read — the only fjall touch left on the
    /// ack path post-#226).
    ///
    /// Run: `cargo test -p kiseki-composition --release \
    ///       measure_hydration_apply_cost -- --ignored --nocapture`
    #[test]
    #[ignore = "perf probe: hydration apply cost vs batch size (real-disk fsync)"]
    #[allow(clippy::too_many_lines, clippy::cast_precision_loss)]
    fn measure_hydration_apply_cost_vs_batch_size() {
        use std::time::Instant;

        let probe_root =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/probe-231");
        let _ = std::fs::remove_dir_all(&probe_root);
        std::fs::create_dir_all(&probe_root).unwrap();

        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let mk_seq = |i: u64| {
            PerspectiveSeq(HybridLogicalClock {
                physical_ms: 1_700_000_000_000 + i,
                logical: 0,
                node_id: NodeId(3),
            })
        };
        let mk_comp = |id: CompositionId| Composition {
            id,
            tenant_id: OrgId(uuid::Uuid::from_u128(1)),
            namespace_id: ns,
            shard_id: shard,
            chunks: vec![kiseki_common::ids::ChunkRef::without_secret(
                kiseki_common::ids::ChunkId([7u8; 32]),
            )],
            version: 1,
            size: 65_536,
            has_inline_data: false,
            content_type: None,
            chunk_plaintext_lens: Vec::new(),
            chunk_locations: Vec::new(),
            node: crate::node::Node::default(),
            hashed_key: [0; 32],
            refs_in: None,
        };

        println!();
        println!(
            "{:>6} {:>5} {:>10} {:>10} {:>10} {:>10} {:>11} {:>11} {:>11}",
            "batch",
            "round",
            "stage/d µs",
            "build/d µs",
            "commit/d µs",
            "fsync ms",
            "fsync/d µs",
            "total/d µs",
            "real/d µs",
        );

        for &batch_size in &[100u64, 500, 1000, 2000, 5000] {
            // Two stores per batch size: `split` (manual decomposition)
            // and `real` (the production `apply_hydration_batch`).
            let split_dir = probe_root.join(format!("split-{batch_size}"));
            let real_dir = probe_root.join(format!("real-{batch_size}"));
            std::fs::create_dir_all(&split_dir).unwrap();
            std::fs::create_dir_all(&real_dir).unwrap();
            let split = FjallStorage::open(&split_dir).unwrap();
            let real = FjallStorage::open(&real_dir).unwrap();

            for round in 0..3u64 {
                // Fresh, modern-shape Create payloads (same shape the
                // ingress emits post-P4: S3-style name + perspective-seq).
                let base = u128::from(round) * u128::from(batch_size) + 1;
                let payloads: Vec<(CompositionId, Vec<u8>)> = (0..batch_size)
                    .map(|i| {
                        let id = CompositionId(uuid::Uuid::from_u128(
                            base + u128::from(i) + (u128::from(batch_size) << 64),
                        ));
                        let name = format!(
                            "bench/run-2026-06-10/objects/obj-{:08}",
                            base + u128::from(i)
                        );
                        (
                            id,
                            crate::composition::encode_composition_create_payload(
                                id,
                                ns,
                                65_536,
                                Some(&name),
                                &[],
                                Some(mk_seq(i)),
                            ),
                        )
                    })
                    .collect();

                // ---- stage: decode + view-miss point read + map insert
                let t = Instant::now();
                let mut staged: std::collections::HashMap<CompositionId, Composition> =
                    std::collections::HashMap::new();
                let mut name_inserts: Vec<(
                    NamespaceId,
                    String,
                    CompositionId,
                    Option<PerspectiveSeq>,
                )> = Vec::new();
                for (id, payload) in &payloads {
                    let (comp_id, ns_id, size, name, _lens, seq, _node, _) =
                        crate::composition::decode_composition_create_payload(payload).unwrap();
                    // The hydrator's `Staging::view` miss = one fjall
                    // point read per fresh Create.
                    assert!(split.get(comp_id).unwrap().is_none());
                    let mut comp = mk_comp(comp_id);
                    comp.size = size;
                    staged.insert(comp_id, comp);
                    name_inserts.push((ns_id, name.unwrap(), *id, seq));
                }
                let stage = t.elapsed();

                // ---- build: encode + LWW/cascade reads + WriteBatch fill
                let t = Instant::now();
                let mut wb = split.db.batch();
                for comp in staged.values() {
                    let bytes = encode_composition(comp).unwrap();
                    wb.insert(&split.comps, comp.id.0.as_bytes().to_vec(), bytes);
                }
                for (ns_id, name, id, seq) in &name_inserts {
                    let name = sealed(*ns_id, name);
                    let new_key = name_key(*ns_id, &name.token);
                    let id_bytes = id.0.as_bytes();
                    // Same 3 point reads `apply_hydration_batch` pays.
                    let stored = split.name_seqs.get(&new_key).unwrap();
                    assert!(stored.is_none(), "fresh name");
                    let _prev = split.names.get(&new_key).unwrap();
                    let _old_rev = split.names_rev.get(id_bytes).unwrap();
                    wb.insert(
                        &split.names,
                        new_key.clone(),
                        encode_name_row(&NameRow {
                            id: *id,
                            file: *id,
                            sealed: name.sealed,
                        }),
                    );
                    wb.insert(&split.names_rev, id_bytes.to_vec(), new_key.clone());
                    wb.insert(
                        &split.name_seqs,
                        new_key,
                        encode_name_seq(seq.unwrap()).to_vec(),
                    );
                }
                wb.insert(
                    &split.meta,
                    meta_keys::last_applied_seq(shard),
                    ((round + 1) * batch_size).to_le_bytes().to_vec(),
                );
                let build = t.elapsed();

                // ---- commit: journal write, no fsync
                let t = Instant::now();
                wb.commit().unwrap();
                let commit = t.elapsed();

                // ---- fsync: the durability barrier
                let t = Instant::now();
                split.db.persist(PersistMode::SyncAll).unwrap();
                let fsync = t.elapsed();

                // ---- cross-check: the real apply_hydration_batch
                let real_batch = HydrationBatch {
                    shard_id: shard,
                    puts: staged.values().cloned().collect(),
                    removes: Vec::new(),
                    owned: Vec::new(),
                    name_ops: name_binds(name_inserts.clone()),
                    namespaces: Vec::new(),
                    new_last_applied_seq: SequenceNumber((round + 1) * batch_size),
                    stuck_state: Some(None),
                    halted: None,
                    migrated_chunk_evictions: Vec::new(),
                    gone: crate::rights::JudgedBy::default(),
                    as_files: Vec::new(),
                };
                let t = Instant::now();
                real.apply_hydration_batch(real_batch).unwrap();
                let real_total = t.elapsed();

                let per = |d: std::time::Duration| d.as_secs_f64() * 1e6 / batch_size as f64;
                println!(
                    "{:>6} {:>5} {:>10.2} {:>10.2} {:>10.2} {:>10.3} {:>11.2} {:>11.2} {:>11.2}",
                    batch_size,
                    round,
                    per(stage),
                    per(build),
                    per(commit),
                    fsync.as_secs_f64() * 1e3,
                    per(fsync),
                    per(stage + build + commit + fsync),
                    per(real_total),
                );
            }
        }

        // ---- P4 ack-path residual: the one fjall touch left on the
        // ack path (`create_with_name_volatile` → `name_lookup`).
        let lookup_dir = probe_root.join("split-5000");
        let store = FjallStorage::open(&lookup_dir).unwrap();
        let t = std::time::Instant::now();
        let n = 10_000u32;
        for i in 0..n {
            let name = format!("bench/run-2026-06-10/objects/obj-{:08}", i % 5000 + 1);
            let _ = store.name_lookup(ns, &token(ns, &name)).unwrap();
        }
        let per_lookup = t.elapsed().as_secs_f64() * 1e6 / f64::from(n);
        println!();
        println!("P4 ack-path residual — name_lookup point read: {per_lookup:.2} µs/op");

        let payload_len = crate::composition::encode_composition_create_payload(
            CompositionId(uuid::Uuid::from_u128(1)),
            ns,
            65_536,
            Some("bench/run-2026-06-10/objects/obj-00000001"),
            &[],
            Some(mk_seq(0)),
        )
        .len();
        println!("create payload size at this shape: {payload_len} B");
    }

    /// Perf GATE — not a probe. One gateway PUT must cost ONE
    /// journal-mutex acquisition and ONE fsync, not two.
    ///
    /// `put_with_name` packs the composition row, the forward name
    /// binding, the reverse name binding and the seq-stamp clear into a
    /// single `WriteBatch`. The `put` + `name_insert` pair it replaced
    /// takes two acquisitions and two fsyncs. That halving was "the
    /// rev-2 hot bottleneck" fix; nothing asserted it until now, so
    /// splitting the batch back apart was a silent regression.
    ///
    /// **Why a COUNT and not a wall clock.** `composition_record` is
    /// ~13.5 ms of a ~25 ms write path — the largest single arm.
    /// `scripts/perf-gate.sh` is a *stacked* 4 KiB put-heavy cell with
    /// `min_ratio = 0.80`, so it cannot attribute a regression to an arm
    /// and tolerates 20% before failing: re-splitting this batch costs
    /// one fsync (~5 ms measured, `kiseki-raft/tests/fsync_isolation.rs`)
    /// and can hide inside that tolerance, especially while another arm
    /// improves and nets it out. A count is exact, needs no quiet
    /// machine: it is independent of how *expensive* an fsync is, so it
    /// runs in Tier 1 on every commit. It still writes under the
    /// workspace `target/` rather than /tmp, for both reasons its
    /// neighbour documents and one more found by running it: /tmp here
    /// is quota-limited and fjall fails with `QuotaExceeded`.
    ///
    /// Fails if someone splits the `WriteBatch`, adds a second write op
    /// to the gateway PUT path, or reintroduces the `put` + `name_insert`
    /// pair there.
    ///
    /// **Caveat, measured in `gateway_put_serializes_on_the_journal_mutex`'s
    /// negative control:** a count is not a cost. An extra
    /// `persist_after_write()` bolted on with no new dirty state is nearly
    /// free, so this gate can fail on a change that costs almost nothing. It
    /// still earns its place, because the regression it exists for — splitting
    /// the batch back into `put` + `name_insert` — puts real work between the
    /// two barriers, making both expensive. Read a failure here as "the shape
    /// changed, go measure", not as "N ms were lost".
    #[test]
    fn gateway_put_costs_one_journal_acquisition_not_two() {
        use std::sync::atomic::Ordering::Relaxed;

        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gate-journal-mutex");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = FjallStorage::open(&dir).unwrap();
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        assert!(
            store.sync_per_write,
            "a freshly opened store must fsync per write, else the \
             fsync half of this gate is vacuous"
        );

        // Arm A — the batched gateway path (`create_with_name`).
        let (ops0, fsy0) = (store.write_ops.load(Relaxed), store.fsyncs.load(Relaxed));
        let comp_a = make_comp(1);
        store
            .put_with_name(comp_a.clone(), ns, sealed(ns, "alpha"))
            .unwrap();
        let a_ops = store.write_ops.load(Relaxed) - ops0;
        let a_fsyncs = store.fsyncs.load(Relaxed) - fsy0;

        // Arm B — the unbatched pair it replaced, as a live control. If
        // this stops costing 2, the comparison has gone stale and the
        // gate above is no longer measuring a halving.
        let (ops1, fsy1) = (store.write_ops.load(Relaxed), store.fsyncs.load(Relaxed));
        let comp_b = make_comp(2);
        store.put(comp_b.clone()).unwrap();
        store
            .name_insert(ns, sealed(ns, "beta"), comp_b.id)
            .unwrap();
        let b_ops = store.write_ops.load(Relaxed) - ops1;
        let b_fsyncs = store.fsyncs.load(Relaxed) - fsy1;

        println!(
            "journal-mutex acquisitions: put_with_name={a_ops} (fsyncs {a_fsyncs}), \
             put+name_insert={b_ops} (fsyncs {b_fsyncs})"
        );

        assert_eq!(
            a_ops, 1,
            "put_with_name took {a_ops} journal-mutex acquisitions, not 1 — the \
             single-WriteBatch gateway PUT path has regressed; composition_record \
             is the largest arm of the write path and the stacked perf-gate cannot \
             see this"
        );
        assert_eq!(
            a_fsyncs, 1,
            "put_with_name issued {a_fsyncs} fsyncs, not 1 — each extra fsync is \
             ~5 ms on the PUT path"
        );
        assert_eq!(
            b_ops, 2,
            "control arm (put + name_insert) took {b_ops} acquisitions, not 2 — the \
             baseline this gate compares against has changed, so re-derive the \
             invariant before trusting the assertions above"
        );
        assert_eq!(
            b_fsyncs, 2,
            "control arm issued {b_fsyncs} fsyncs, not 2 — see above"
        );

        // The write actually happened: a counting gate must not pass on
        // a path that silently did nothing.
        assert_eq!(
            store.name_lookup(ns, &token(ns, "alpha")).unwrap(),
            Some(comp_a.id)
        );
        assert_eq!(store.get(comp_a.id).unwrap(), Some(comp_a));
        assert_eq!(
            store.name_lookup(ns, &token(ns, "beta")).unwrap(),
            Some(comp_b.id)
        );
    }

    /// Perf GATE + measurement: the gateway PUT path **serializes on fjall's
    /// journal mutex**, and this pins how badly.
    ///
    /// `CompositionStorage::put`/`put_with_name` take `&self`, not `&mut self`,
    /// explicitly because "persistent backends rely on fjall's internal
    /// journal-mutex for serialization" (see the trait doc in `storage.rs`).
    /// So N concurrent gateway PUTs against ONE store cost ~N barriers in
    /// series, while N PUTs against N stores cost ~1 barrier in parallel.
    ///
    /// **Why this probe exists, and why the sibling count-gate was not enough.**
    /// `gateway_put_costs_one_journal_acquisition_not_two` proves the PUT takes
    /// exactly one acquisition and one fsync. Measured here and in
    /// `kiseki-raft/tests/fsync_isolation.rs`, one fsync is ~5 ms — but the
    /// `composition_record` span is ~13.5 ms, the largest arm of the write
    /// path. Stage/build/commit are ~3 us per op
    /// (`measure_hydration_apply_cost_vs_batch_size`), so the missing ~8 ms is
    /// not CPU and not the barrier the count-gate guards: it is *waiting* for
    /// the mutex. A single-threaded count test cannot see that by construction.
    ///
    /// **What this gate does NOT catch — measured, not reasoned.** It does not
    /// detect a change in acquisition count. Injecting a second
    /// `persist_after_write()` into `put_with_name` moved the ratio from 7.58x
    /// to 5.06x — DOWN, and still passing. Two reasons, both worth knowing:
    /// a second `PersistMode::SyncAll` straight after the first is nearly free
    /// (fjall has nothing newly dirty to flush), so acquisition *count* is an
    /// unreliable proxy for barrier *cost*; and both arms scale together, so no
    /// ratio of them can isolate the count. Use the sibling count-gate for
    /// that. The two gates are complementary and neither substitutes for the
    /// other.
    ///
    /// Run-to-run spread on the shared arm was 30.6-38.9 ms across runs even at
    /// min-of-3, which is why the band below is wide rather than tight.
    ///
    /// **The assertion is two-sided, on a RATIO, deliberately.**
    /// - Upper bound: catches super-linear degradation — a lock convoy or
    ///   thundering herd where contention costs more than one-barrier-each.
    ///   It does NOT catch acquisition count, per the paragraph above.
    /// - Lower bound: if the ratio collapses toward 1, the serialization is
    ///   GONE — which is the known lever (shard the store / one Database per
    ///   shard, ADR-022 rev-6 did exactly this for the Raft log). That is good
    ///   news, and it must still fail: the number below would then be stale and
    ///   the budget in `specs/performance/roadmap-2026-06.md` would need re-deriving.
    ///   A gate that silently passes through an improvement stops describing
    ///   the system.
    ///
    /// Ratio, not wall clock, so it survives a noisy host; min-of-REPS to damp
    /// scheduler noise. Writes under `target/`, never /tmp — tmpfs fsync is
    /// free (hiding the effect) and /tmp here is quota-limited.
    ///
    /// # Why this is `#[ignore]`d — it is an instrument, not a gate
    ///
    /// It was committed un-ignored and that was wrong. Unlike the canonical
    /// shape probe (`tests/pending_overlay_scaling.rs`), whose two arms scale
    /// TOGETHER so host load hurts both equally, this one compares a
    /// *serialized* arm against a *parallel* arm. Starve the parallel arm of
    /// cores and the ratio collapses toward 1 — not because the serialization
    /// went away, but because nothing could run in parallel to contrast with.
    ///
    /// Measured, not reasoned: standalone it reports **6.7–7.6×**; inside
    /// `make verify` (2,713 tests at nextest's default parallelism) it
    /// reported **1.72×** and tripped its own `> 2.0` lower bound. The
    /// workspace nextest config already documents this class — "tests that
    /// pass in 80 ms in isolation take >180 s under workspace load"
    /// (`.config/nextest.toml`). A `test-group` does not fix it: that caps
    /// concurrency *within* the group while the rest of the suite still
    /// competes.
    ///
    /// The load-insensitive guard is the sibling test
    /// `gateway_put_costs_one_journal_acquisition_not_two`, which counts
    /// acquisitions instead of timing them and stays in Tier 1. Run this one
    /// on a quiet machine:
    ///
    /// ```sh
    /// cargo nextest run -p kiseki-composition --release \
    ///     --run-ignored=only journal_mutex
    /// ```
    #[test]
    #[ignore = "slow: perf instrument — contrasts a serialized arm with a PARALLEL one, so it                 needs real idle cores; measured 1.72x under workspace-parallel load vs 6.7-7.6x                 standalone. Not a gate; the count gate is."]
    #[allow(clippy::cast_precision_loss)] // N and REPS are small literals
    #[allow(clippy::too_many_lines)]
    fn gateway_put_serializes_on_the_journal_mutex() {
        use std::sync::Arc;
        use std::sync::Barrier;
        use std::time::Instant;

        const N: usize = 8;
        const REPS: usize = 3;
        /// A busy moment of the host hides the serialization (CI, twice:
        /// 1.18x and 1.24x). One that is really gone stays gone, so the test
        /// fails only when three measurements in a row miss the bounds.
        const ATTEMPTS: usize = 3;

        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/gate-journal-contention");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let ns = NamespaceId(uuid::Uuid::from_u128(2));

        // Time N concurrent put_with_name, each thread i using stores[i % len].
        // len == 1 -> all contend on one journal mutex; len == N -> none do.
        let run = |stores: &[Arc<FjallStorage>], tag: &str, attempt: usize| -> f64 {
            let mut best = f64::MAX;
            for rep in attempt * REPS..(attempt + 1) * REPS {
                let barrier = Arc::new(Barrier::new(N));
                let t = std::thread::scope(|scope| {
                    let handles: Vec<_> = (0..N)
                        .map(|i| {
                            let store = Arc::clone(&stores[i % stores.len()]);
                            let b = Arc::clone(&barrier);
                            // Sealed before the clock starts: that is CPU work both
                            // arms do in parallel, and it hides the journal's share.
                            let name = sealed(ns, &format!("{tag}-r{rep}-op{i}"));
                            #[allow(clippy::cast_possible_truncation)]
                            let comp = make_comp((rep * N + i + 1) as u8);
                            scope.spawn(move || {
                                b.wait();
                                store.put_with_name(comp, ns, name).unwrap();
                            })
                        })
                        .collect();
                    let start = Instant::now();
                    for h in handles {
                        h.join().unwrap();
                    }
                    start.elapsed().as_secs_f64() * 1000.0
                });
                best = best.min(t);
            }
            best
        };

        // Arm A — one store, N writers: barriers serialize.
        let shared = vec![Arc::new(FjallStorage::open(&root.join("shared")).unwrap())];
        assert!(
            shared[0].sync_per_write,
            "contention is only visible when each write fsyncs"
        );
        // Arm B — N stores, N writers: barriers run in parallel.
        let isolated: Vec<Arc<FjallStorage>> = (0..N)
            .map(|i| Arc::new(FjallStorage::open(&root.join(format!("iso-{i}"))).unwrap()))
            .collect();
        // What one barrier costs here, without a store around it.
        let barrier_ms = || {
            use std::io::Write as _;
            let mut file = std::fs::File::create(root.join("barrier")).unwrap();
            (0..20)
                .map(|_| {
                    file.write_all(&[7; 512]).unwrap();
                    let start = Instant::now();
                    file.sync_data().unwrap();
                    start.elapsed().as_secs_f64() * 1000.0
                })
                .fold(f64::MAX, f64::min)
        };
        let mut ratio = 0.0;
        let mut parallel_ms = f64::MAX;
        for attempt in 0..ATTEMPTS {
            let shared_ms = run(&shared, "shared", attempt);
            let isolated_ms = run(&isolated, "iso", attempt);
            ratio = shared_ms / isolated_ms.max(1e-9);
            println!();
            println!("journal-mutex contention, N={N} concurrent gateway PUTs (min of {REPS}):");
            println!(
                "  one shared store : {shared_ms:8.2} ms  ({:6.2} ms/op serialized)",
                shared_ms / N as f64
            );
            println!(
                "  {N} isolated stores: {isolated_ms:8.2} ms  ({:6.2} ms/op parallel)",
                isolated_ms / N as f64
            );
            println!("  ratio            : {ratio:8.2}x   (ideal serialization = {N}x)");
            println!();

            parallel_ms = parallel_ms.min(isolated_ms);
            if ratio > 2.0 && ratio < 3.0 * N as f64 {
                break;
            }
        }
        // N barriers in a row cannot take twice the parallel arm's time where
        // a barrier is nearly free (CI's virtual disk: 0.5 ms for the arm).
        let eight_syncs_ms = barrier_ms() * N as f64;
        if ratio <= 2.0 && eight_syncs_ms <= 2.0 * parallel_ms {
            println!(
                "not measurable on this disk: {N} barriers take {eight_syncs_ms:.2} ms, \
                 the parallel arm {parallel_ms:.2} ms"
            );
            return;
        }

        assert!(
            ratio > 2.0,
            "N={N} concurrent PUTs on ONE store took only {ratio:.2}x the time of N \
             on N stores. The journal-mutex serialization this gate documents is \
             gone -- if that is deliberate (the store was sharded, as ADR-022 rev-6 \
             did for the Raft log) this is GOOD NEWS, but the composition_record \
             budget in specs/performance/roadmap-2026-06.md was derived from the serialized \
             regime and must be re-measured. Update this bound in the same commit."
        );
        assert!(
            ratio < 3.0 * N as f64,
            "N={N} concurrent PUTs on ONE store took {ratio:.2}x -- far past the {N}x \
             that one-barrier-each serialization predicts. Each PUT is likely taking \
             more than one journal-mutex acquisition under contention; see \
             gateway_put_costs_one_journal_acquisition_not_two for the single-threaded \
             count."
        );

        // Not vacuous: every write landed, in both arms.
        for i in 0..N {
            let want = format!("shared-r0-op{i}");
            assert!(
                shared[0]
                    .name_lookup(ns, &token(ns, &want))
                    .unwrap()
                    .is_some(),
                "shared arm lost the write for {want}"
            );
        }
    }

    fn make_comp(idx: u8) -> Composition {
        use kiseki_common::ids::ChunkId;
        use kiseki_common::ids::ShardId;
        Composition {
            id: CompositionId(uuid::Uuid::from_u128(u128::from(idx))),
            tenant_id: OrgId(uuid::Uuid::from_u128(1)),
            namespace_id: NamespaceId(uuid::Uuid::from_u128(2)),
            shard_id: ShardId(uuid::Uuid::from_u128(1)),
            chunks: vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                [idx; 32],
            ))],
            version: 1,
            size: u64::from(idx) * 100,
            has_inline_data: false,
            content_type: None,
            chunk_plaintext_lens: Vec::new(),
            chunk_locations: Vec::new(),
            node: crate::node::Node::default(),
            hashed_key: [0; 32],
            refs_in: None,
        }
    }

    #[test]
    fn put_get_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallStorage::open(dir.path()).unwrap();
        let comp = make_comp(7);
        store.put(comp.clone()).unwrap();
        assert_eq!(store.get(comp.id).unwrap(), Some(comp));
    }

    #[test]
    fn name_insert_lookup_remove() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallStorage::open(dir.path()).unwrap();
        let id = CompositionId(uuid::Uuid::from_u128(42));
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        store.name_insert(ns, sealed(ns, "alpha"), id).unwrap();
        assert_eq!(
            store.name_lookup(ns, &token(ns, "alpha")).unwrap(),
            Some(id)
        );
        assert_eq!(store.name_for(id).unwrap(), Some((ns, sealed(ns, "alpha"))));
        assert!(store.name_remove(ns, &token(ns, "alpha")).unwrap());
        assert_eq!(store.name_lookup(ns, &token(ns, "alpha")).unwrap(), None);
        assert_eq!(store.name_for(id).unwrap(), None);
    }

    /// @lemma I-Acc10. Who asks for it during a rename is not told that it has
    /// none.
    #[test]
    fn an_object_that_is_being_renamed_has_a_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallStorage::open(dir.path()).unwrap();
        let id = CompositionId(uuid::Uuid::from_u128(42));
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        store.name_insert(ns, sealed(ns, "a"), id).unwrap();
        std::thread::scope(|threads| {
            let renaming = threads.spawn(|| {
                for n in 0..150 {
                    let to = ["b", "a"][n % 2];
                    store.name_insert(ns, sealed(ns, to), id).unwrap();
                }
            });
            while !renaming.is_finished() {
                assert!(store.name_for(id).unwrap().is_some());
            }
        });
    }

    #[test]
    fn name_list_scans_one_namespace() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallStorage::open(dir.path()).unwrap();
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        for (i, n) in ["alpha", "beta", "alphabet"].iter().enumerate() {
            let id = CompositionId(uuid::Uuid::from_u128(i as u128 + 100));
            store.name_insert(ns, sealed(ns, n), id).unwrap();
        }
        // A longer namespace must not leak into the scan.
        let other = NamespaceId(uuid::Uuid::from_u128(3));
        let stray = CompositionId(uuid::Uuid::from_u128(200));
        store
            .name_insert(other, sealed(other, "alpha"), stray)
            .unwrap();
        let mut all: Vec<String> = store
            .name_list(ns)
            .unwrap()
            .iter()
            .map(|(n, ..)| crate::naming::NameKey::open(&key(), n).unwrap())
            .collect();
        all.sort();
        assert_eq!(all, ["alpha", "alphabet", "beta"]);
    }

    /// I-NG4: a scan that runs while a file is renamed finds it once, under
    /// one name or the other.
    #[test]
    fn a_listing_has_a_file_once_while_it_is_renamed() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let dir = tempfile::tempdir().unwrap();
        let store = FjallStorage::open(dir.path()).unwrap();
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let id = |n: u128| CompositionId(uuid::Uuid::from_u128(n));
        let bind = |name: String, id| NameOp::Bind {
            ns,
            name: sealed(ns, &name),
            id,
            file: id,
            seq: None,
        };
        let apply = |name_ops| {
            let mut batch = HydrationBatch::advance(shard, SequenceNumber(1));
            batch.name_ops = name_ops;
            store.apply_hydration_batch(batch).unwrap();
        };
        let others = (1..200).map(|n| bind(format!("other-{n}"), id(n)));
        apply(others.chain([bind("name-0".into(), id(500))]).collect());

        let done = AtomicBool::new(false);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                for n in 1..300 {
                    apply(vec![bind(format!("name-{}", n % 7), id(500))]);
                }
                done.store(true, SeqCst);
            });
            while !done.load(SeqCst) {
                let names = store.name_list(ns).unwrap();
                let found = names.iter().filter(|(_, id_, _)| *id_ == id(500));
                assert_eq!(found.count(), 1);
                assert_eq!(names.len(), 200);
            }
        });
    }

    #[test]
    fn persistence_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let comp = make_comp(11);
        {
            let store = FjallStorage::open(dir.path()).unwrap();
            store.put(comp.clone()).unwrap();
        }
        let store = FjallStorage::open(dir.path()).unwrap();
        assert_eq!(store.get(comp.id).unwrap(), Some(comp));
    }

    // -- ADR-047 MF-1 / MF-9 LWW guard, persistent backend --------------

    fn ps(physical_ms: u64, logical: u32, node: u64) -> PerspectiveSeq {
        PerspectiveSeq(HybridLogicalClock {
            physical_ms,
            logical,
            node_id: NodeId(node),
        })
    }

    #[test]
    fn fjall_bind_guard_async_newer_wins() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallStorage::open(dir.path()).unwrap();
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        let id1 = CompositionId(uuid::Uuid::from_u128(1));
        let id2 = CompositionId(uuid::Uuid::from_u128(2));
        assert!(store
            .name_insert_with_seq(ns, sealed(ns, "k"), id1, Some(ps(2, 0, 1)))
            .unwrap());
        assert!(store
            .name_insert_with_seq(ns, sealed(ns, "k"), id2, Some(ps(3, 0, 1)))
            .unwrap());
        assert_eq!(store.name_lookup(ns, &token(ns, "k")).unwrap(), Some(id2));
        assert_eq!(
            store.name_seq_lookup(ns, &token(ns, "k")).unwrap(),
            Some(ps(3, 0, 1))
        );
    }

    #[test]
    fn fjall_bind_guard_async_older_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallStorage::open(dir.path()).unwrap();
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        let id1 = CompositionId(uuid::Uuid::from_u128(1));
        let id2 = CompositionId(uuid::Uuid::from_u128(2));
        assert!(store
            .name_insert_with_seq(ns, sealed(ns, "k"), id1, Some(ps(3, 0, 1)))
            .unwrap());
        assert!(!store
            .name_insert_with_seq(ns, sealed(ns, "k"), id2, Some(ps(2, 0, 1)))
            .unwrap());
        assert_eq!(store.name_lookup(ns, &token(ns, "k")).unwrap(), Some(id1));
        assert_eq!(
            store.name_seq_lookup(ns, &token(ns, "k")).unwrap(),
            Some(ps(3, 0, 1))
        );
    }

    #[test]
    fn fjall_name_index_snapshot_round_trip_preserves_seq() {
        let dir = tempfile::tempdir().unwrap();
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        let id1 = CompositionId(uuid::Uuid::from_u128(1));
        {
            let store = FjallStorage::open(dir.path()).unwrap();
            assert!(store
                .name_insert_with_seq(ns, sealed(ns, "k"), id1, Some(ps(42, 7, 9)))
                .unwrap());
        }
        // Re-open: the per-name seq must survive a restart (fjall WAL).
        let store = FjallStorage::open(dir.path()).unwrap();
        assert_eq!(store.name_lookup(ns, &token(ns, "k")).unwrap(), Some(id1));
        assert_eq!(
            store.name_seq_lookup(ns, &token(ns, "k")).unwrap(),
            Some(ps(42, 7, 9))
        );
        // And the LWW guard still works post-restart.
        assert!(!store
            .name_insert_with_seq(
                ns,
                sealed(ns, "k"),
                CompositionId(uuid::Uuid::from_u128(99)),
                Some(ps(41, 0, 0))
            )
            .unwrap());
        assert_eq!(store.name_lookup(ns, &token(ns, "k")).unwrap(), Some(id1));
    }

    #[test]
    fn fjall_sync_clears_seq_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallStorage::open(dir.path()).unwrap();
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        let id1 = CompositionId(uuid::Uuid::from_u128(1));
        let id2 = CompositionId(uuid::Uuid::from_u128(2));
        assert!(store
            .name_insert_with_seq(ns, sealed(ns, "k"), id1, Some(ps(5, 0, 1)))
            .unwrap());
        // Sync overwrite clears the stamp.
        store.name_insert(ns, sealed(ns, "k"), id2).unwrap();
        assert_eq!(store.name_lookup(ns, &token(ns, "k")).unwrap(), Some(id2));
        assert_eq!(store.name_seq_lookup(ns, &token(ns, "k")).unwrap(), None);
    }

    // ADR-040 §D6.2: per-shard attribution, export and atomic install.

    fn hyd_batch(
        shard: ShardId,
        puts: Vec<Composition>,
        names: Vec<(NamespaceId, String, CompositionId, Option<PerspectiveSeq>)>,
        to: u64,
    ) -> HydrationBatch {
        let mut b = HydrationBatch::advance(shard, SequenceNumber(to));
        b.puts = puts;
        b.name_ops = name_binds(names);
        b
    }

    #[test]
    fn a_shard_base_holds_only_the_rows_that_shards_log_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallStorage::open(dir.path()).unwrap();
        let (a, b) = (
            ShardId(uuid::Uuid::from_u128(10)),
            ShardId(uuid::Uuid::from_u128(11)),
        );
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        let (c1, c2, c3) = (make_comp(1), make_comp(2), make_comp(3));
        store
            .apply_hydration_batch(hyd_batch(
                a,
                vec![c1.clone(), c2.clone()],
                vec![(ns, "one".into(), c1.id, None)],
                7,
            ))
            .unwrap();
        store
            .apply_hydration_batch(hyd_batch(b, vec![c3.clone()], Vec::new(), 4))
            .unwrap();
        // A row written directly (not by a hydrator) belongs to no shard.
        store.put(make_comp(4)).unwrap();

        let base = store.export_shard_base(a).unwrap();
        assert_eq!(base.last_applied, SequenceNumber(7));
        let mut ids: Vec<_> = base.compositions.iter().map(|c| c.id).collect();
        ids.sort_by_key(|i| i.0);
        assert_eq!(ids, vec![c1.id, c2.id]);
        assert_eq!(
            base.names,
            vec![(ns, sealed(ns, "one"), c1.id, c1.id, None)]
        );

        // A remove drops the attribution with the row.
        let mut rm = HydrationBatch::advance(a, SequenceNumber(8));
        rm.removes = vec![c2.id];
        store.apply_hydration_batch(rm).unwrap();
        let base = store.export_shard_base(a).unwrap();
        assert_eq!(base.compositions.len(), 1);
        assert_eq!(base.last_applied, SequenceNumber(8));
    }

    /// Page after page, each row once, with the shard that wrote it.
    #[test]
    fn the_rows_of_a_frozen_store_come_by_pages() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallStorage::open(dir.path()).unwrap();
        let shard = ShardId(uuid::Uuid::from_u128(10));
        let three = [1, 2, 4].map(make_comp).to_vec();
        let batch = hyd_batch(shard, three, Vec::new(), 7);
        store.apply_hydration_batch(batch).unwrap();
        // No log wrote this one.
        store.put(make_comp(3)).unwrap();
        let frozen = store.freeze().unwrap();
        store.put(make_comp(5)).unwrap();

        let page = |after: Option<u8>, at_most| -> Vec<_> {
            let after = after.map(|n| make_comp(n).id);
            let rows = frozen.rows_after(after, at_most).unwrap();
            rows.into_iter().map(|(row, of)| (row.id, of)).collect()
        };
        let [one, two, three, four] = [1, 2, 3, 4].map(|n| make_comp(n).id);
        assert_eq!(page(None, 2), [(one, Some(shard)), (two, Some(shard))]);
        assert_eq!(page(Some(2), 2), [(three, None), (four, Some(shard))]);
        assert_eq!(page(Some(4), 2), []);
    }

    /// Whichever way a directory comes into the store, and after a restart.
    #[test]
    fn a_store_knows_that_it_has_directories() {
        let shard = ShardId(uuid::Uuid::from_u128(10));
        let mut directory = make_comp(1);
        directory.node.kind = crate::node::NodeKind::Directory;
        let ns = directory.namespace_id;
        let other = NamespaceId(uuid::Uuid::from_u128(77));
        let has = |store: &FjallStorage| {
            assert!(!store.may_have_directories(other).unwrap());
            store.may_have_directories(ns).unwrap()
        };

        let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
        let open = |i: usize| FjallStorage::open(dirs[i].path()).unwrap();
        let hydrated = open(0);
        hydrated
            .apply_hydration_batch(hyd_batch(shard, vec![make_comp(2)], Vec::new(), 1))
            .unwrap();
        assert!(!has(&hydrated));
        hydrated
            .apply_hydration_batch(hyd_batch(shard, vec![directory.clone()], Vec::new(), 2))
            .unwrap();
        assert!(has(&hydrated));
        let received = open(1);
        received
            .install_shard_base(hydrated.export_shard_base(shard).unwrap(), &[])
            .unwrap();
        assert!(has(&received));
        let direct = open(2);
        direct
            .put_with_name(directory, ns, sealed(ns, "d"))
            .unwrap();
        assert!(has(&direct));
        drop((hydrated, received, direct));
        for i in 0..3 {
            assert!(has(&open(i)), "{i}");
        }
    }

    #[test]
    fn installing_a_shard_base_replaces_that_shard_and_clears_its_halt() {
        let donor_dir = tempfile::tempdir().unwrap();
        let donor = FjallStorage::open(donor_dir.path()).unwrap();
        let (a, b) = (
            ShardId(uuid::Uuid::from_u128(10)),
            ShardId(uuid::Uuid::from_u128(11)),
        );
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        let (c1, c2) = (make_comp(1), make_comp(2));
        donor
            .apply_hydration_batch(hyd_batch(
                a,
                vec![c1.clone(), c2.clone()],
                vec![(ns, "one".into(), c1.id, None)],
                40,
            ))
            .unwrap();
        let base = donor.export_shard_base(a).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let store = FjallStorage::open(dir.path()).unwrap();
        // The receiver has a stale row of shard a, a row of shard b, and a
        // halted shard a.
        let stale = make_comp(9);
        let other = make_comp(5);
        store
            .apply_hydration_batch(hyd_batch(a, vec![stale.clone()], Vec::new(), 3))
            .unwrap();
        store
            .apply_hydration_batch(hyd_batch(b, vec![other.clone()], Vec::new(), 6))
            .unwrap();
        let mut halt = HydrationBatch::advance(a, SequenceNumber(3));
        halt.halted = Some(true);
        store.apply_hydration_batch(halt).unwrap();

        store.install_shard_base(base, &[]).unwrap();
        assert_eq!(store.last_applied_seq(a).unwrap(), SequenceNumber(40));
        assert!(!store.halted(a).unwrap());
        assert_eq!(store.get(c1.id).unwrap(), Some(c1.clone()));
        assert_eq!(store.get(c2.id).unwrap(), Some(c2));
        assert_eq!(
            store.name_lookup(ns, &token(ns, "one")).unwrap(),
            Some(c1.id)
        );
        assert_eq!(
            store.get(stale.id).unwrap(),
            None,
            "the shard's old rows are replaced"
        );
        assert_eq!(
            store.get(other.id).unwrap(),
            Some(other),
            "another shard is untouched"
        );
        assert_eq!(store.last_applied_seq(b).unwrap(), SequenceNumber(6));

        // It survives a reopen.
        drop(store);
        let store = FjallStorage::open(dir.path()).unwrap();
        assert_eq!(store.last_applied_seq(a).unwrap(), SequenceNumber(40));
        assert_eq!(store.export_shard_base(a).unwrap().compositions.len(), 2);
    }

    /// A failed sync leaves the cut applied in memory. The next try finds the
    /// position there, and must not take that for durable.
    #[test]
    fn a_cut_that_was_given_already_is_synced_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = FjallStorage::open(dir.path()).unwrap();
        let part = GivenPart {
            from: ShardId(uuid::Uuid::from_u128(1)),
            to: ShardId(uuid::Uuid::from_u128(2)),
            start: [0x80; 32],
            end: [0xff; 32],
            cut: SequenceNumber(5),
            at: Some(SequenceNumber(5)),
        };
        let syncs = || {
            let syncs = &store.hydration_sync.syncs;
            syncs.load(std::sync::atomic::Ordering::Relaxed)
        };
        store.give_rows(&part).unwrap();
        let first = syncs();
        store.give_rows(&part).unwrap();
        assert_eq!(syncs(), first + 1);
        assert_eq!(store.given(part.from).unwrap(), [part]);
    }

    /// H5 of the review of ADR-033 §3b: how long a node's reads of a namespace wait for a cut.
    #[test]
    #[ignore = "slow: writes 110,000 rows"]
    fn measure_what_a_cut_costs_a_store() {
        for rows in [10_000u128, 100_000] {
            let dir = tempfile::tempdir().unwrap();
            let store = FjallStorage::open(dir.path()).unwrap();
            let shard = |n: u128| ShardId(uuid::Uuid::from_u128(n));
            let ns = NamespaceId(uuid::Uuid::from_u128(1));
            for first in (0..rows).step_by(1000) {
                let made = (first..first + 1000).map(|n| {
                    let mut comp = make_comp(1);
                    comp.id = CompositionId(uuid::Uuid::from_u128(n * 0x9e37_79b9_7f4a_7c15));
                    comp
                });
                let made: Vec<_> = made.collect();
                let name = |c: &Composition| (ns, c.id.0.to_string(), c.id, None);
                let names = made.iter().map(name).collect();
                let at = u64::try_from(first).unwrap() + 1000;
                store
                    .apply_hydration_batch(hyd_batch(shard(1), made, names, at))
                    .unwrap();
            }
            let cut = SequenceNumber(u64::try_from(rows).unwrap() + 1);
            let part = GivenPart {
                from: shard(1),
                to: shard(2),
                start: compute_half(),
                end: [0xff; 32],
                cut,
                at: Some(cut),
            };
            let began = std::time::Instant::now();
            store.give_rows(&part).unwrap();
            let took = began.elapsed();
            let went = store.export_shard_base(shard(2)).unwrap().compositions;
            println!("{rows} rows: {took:?} for {} that went", went.len());
        }
    }

    fn compute_half() -> [u8; 32] {
        let mut half = [0; 32];
        half[0] = 0x80;
        half
    }

    /// In a merge the hydrator of the shard that ends and that of the one that takes
    /// its rows over both add to what the latter knows of removed directories.
    #[test]
    fn two_hydrators_note_removed_directories_for_the_same_shard() {
        const EACH: u128 = 300;
        let dir = tempfile::tempdir().unwrap();
        let store = FjallStorage::open(dir.path()).unwrap();
        let shard = |n: u128| ShardId(uuid::Uuid::from_u128(n));
        let taker = shard(1);
        let batch = |of: ShardId, judged_by: ShardId, seq: u128| HydrationBatch {
            shard_id: of,
            puts: Vec::new(),
            owned: Vec::new(),
            removes: Vec::new(),
            name_ops: Vec::new(),
            namespaces: Vec::new(),
            new_last_applied_seq: SequenceNumber(u64::try_from(seq).unwrap()),
            stuck_state: None,
            halted: None,
            migrated_chunk_evictions: Vec::new(),
            gone: JudgedBy::of([(judged_by, SequenceNumber(1))]),
            as_files: Vec::new(),
        };
        for n in 0..EACH {
            let ends = batch(shard(1000 + n), shard(2000 + n), 1);
            store.apply_hydration_batch(ends).unwrap();
        }
        std::thread::scope(|s| {
            s.spawn(|| {
                for n in 0..EACH {
                    let ends = shard(1000 + n);
                    let part = GivenPart::whole(ends, taker, SequenceNumber(2), None);
                    store.give_rows(&part).unwrap();
                }
            });
            s.spawn(|| {
                for n in 0..EACH {
                    let own = batch(taker, shard(3000 + n), n + 1);
                    store.apply_hydration_batch(own).unwrap();
                }
            });
        });
        let noted = CompositionStorage::export_shard_base(&store, taker).unwrap();
        let every = usize::try_from(2 * EACH).unwrap();
        assert_eq!(noted.gone.positions().len(), every);
    }

    #[test]
    fn a_store_with_rows_of_an_older_version_is_refused_at_open() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = FjallStorage::open(dir.path()).unwrap();
            let older = [COMPOSITION_RECORD_SCHEMA_VERSION - 1];
            store.meta.insert(meta_keys::SCHEMA_VERSION, older).unwrap();
            store.db.persist(PersistMode::SyncAll).unwrap();
        }
        let opened = FjallStorage::open(dir.path());
        assert!(matches!(
            opened,
            Err(PersistentStoreError::LayoutTooOld { .. })
        ));
    }

    #[test]
    fn a_store_without_the_attribution_layout_is_refused_at_open() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = FjallStorage::open(dir.path()).unwrap();
            store.meta.remove(meta_keys::LAYOUT).unwrap();
            store.db.persist(PersistMode::SyncAll).unwrap();
        }
        match FjallStorage::open(dir.path()) {
            Err(PersistentStoreError::LayoutTooOld {
                found: 1,
                required: STORE_LAYOUT,
            }) => {}
            Err(e) => panic!("wrong error: {e}"),
            Ok(_) => panic!("a layout-1 store was opened"),
        }
    }
}
