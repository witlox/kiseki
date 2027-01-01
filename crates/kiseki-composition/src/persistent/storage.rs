//! `CompositionStorage` trait + `MemoryStorage` impl (ADR-040).
//!
//! The trait is the seam where `CompositionStore` decouples its
//! `comp_id` → `Composition` map from the in-memory `HashMap`. Two
//! implementations satisfy it:
//!
//!   - `MemoryStorage` — `HashMap` + plain fields. Used by tests and
//!     by single-node deployments without `KISEKI_DATA_DIR`. Keeps
//!     existing behavior bit-compatible.
//!   - `FjallStorage` (in `fjall.rs`) — fjall-backed (LSM keyspace
//!     with WAL). Replaced redb on the write-heavy path 2026-05-06
//!     per ADR-022's escape clause; metric and durability knobs are
//!     unchanged.
//!
//! Hydrator state (`last_applied_seq`, `stuck_at_seq`,
//! `stuck_retries`, `halted`) lives in the storage so the persistent
//! backend can commit data + meta in a single atomic batch (I-CP1).

use std::collections::HashMap;
use std::sync::Arc;

use kiseki_common::ids::{CompositionId, NamespaceId, SequenceNumber, ShardId};
use kiseki_common::shard_range::key_in_shard_range_bytes32;
use kiseki_log::intent::PerspectiveSeq;
use kiseki_log::splitting::Born;

use super::counts::Counts;
use super::encoding::NameRow;
use super::error::PersistentStoreError;
use super::frozen::{Frozen, FrozenMemory};
use crate::composition::Composition;
use crate::namespace::Namespace;
use crate::naming::{NameToken, SealedName};
use crate::rights::JudgedBy;

/// ADR-047 MF-1 / MF-9 — per-name LWW guard predicate. Returns `true`
/// iff a bind / unbind with the `incoming` perspective seq should be
/// applied over the `stored` perspective seq.
///
/// Cross-surface rule (see [`CompositionStorage::name_insert_with_seq`]
/// for the long-form contract):
///
/// - `stored = _`, `incoming = None` → accept. Sync surface; Raft
///   commit order is authoritative; unconditional bind.
/// - `stored = None`, `incoming = Some(_)` → accept. `None < Some(_)`,
///   so any async write beats the (implicit) sync floor.
/// - `stored = Some(s_old)`, `incoming = Some(s_new)` → accept iff
///   `s_new >= s_old`, per-key LWW by HLC seq.
///
/// Equality (`s_new == s_old`) accepts so a retry of the same write
/// is idempotent. The skip path (`s_new < s_old`) is the load-bearing
/// case from MF-1: a newer-HLC write incorporated FIRST must not be
/// overwritten by an older-HLC write incorporated SECOND.
#[must_use]
pub fn lww_accepts_bind(stored: Option<PerspectiveSeq>, incoming: Option<PerspectiveSeq>) -> bool {
    match (stored, incoming) {
        // Sync (incoming = None) always wins — unconditional bind.
        // Same accept reasoning covers None stored + Some incoming
        // (None < Some(_)): the merged arm keeps clippy happy.
        (_, None) | (None, Some(_)) => true,
        // Per-key LWW by HLC perspective seq, equality idempotent.
        (Some(s_old), Some(s_new)) => s_new >= s_old,
    }
}

/// Storage backend for the `comp_id` → `Composition` map plus
/// hydrator meta state.
pub trait CompositionStorage: Send + Sync {
    /// Retrieve a composition by id. Returns `None` if absent.
    fn get(&self, id: CompositionId) -> Result<Option<Composition>, PersistentStoreError>;

    /// Number of compositions currently stored. May not be cheap on a
    /// persistent backend — call sparingly.
    fn count(&self) -> Result<u64, PersistentStoreError>;

    /// All compositions in a namespace. Used by the bucket-list path.
    /// Persistent backend implementations are encouraged to maintain
    /// a (`namespace_id` → `comp_id`) secondary index in a future
    /// revision; the current `FjallStorage` impl does a full
    /// partition scan.
    fn list_in_namespace(&self, ns: NamespaceId) -> Result<Vec<Composition>, PersistentStoreError>;

    /// Insert or replace a composition. Used by both the gateway
    /// (`create` / `update` / `set_content_type`) and the hydrator
    /// (when applying a single op outside the batch path).
    ///
    /// `&self` rather than `&mut self`: persistent backends rely on
    /// fjall's internal journal-mutex for serialization, and the
    /// in-memory backend uses interior mutability. This lets
    /// concurrent writers operate on the store without an outer
    /// Mutex around the trait object — fjall's per-write-batch
    /// commit is still atomic.
    fn put(&self, comp: Composition) -> Result<(), PersistentStoreError>;

    /// Remove a composition. Returns `true` if it existed.
    fn remove(&self, id: CompositionId) -> Result<bool, PersistentStoreError>;

    // -- Name index (per-bucket key → composition_id, S3 semantics) --
    //
    // The name index gives the S3 PUT/GET/DELETE/LIST path real
    // key-based naming on top of the composition store. Without it,
    // every PUT just creates a fresh composition UUID and the URL
    // `key` is ignored — making `If-None-Match: *`, GET-by-key and
    // DELETE-by-key impossible to express. The hydrator updates the
    // index from the Create delta's optional `name` field so
    // followers see the same key→id mapping as the leader.
    //
    // I-L7: a name reaches this trait only as the token it is found by
    // and its sealed form. No backend can read or write one in clear.

    /// The key check recorded for `ns` with its first name
    /// ([`crate::naming::NameKey::check`]), `None` if it never had one.
    fn name_check(&self, ns: NamespaceId) -> Result<Option<[u8; 32]>, PersistentStoreError>;

    /// Record `ns`'s key check. The caller has seen that it has none.
    fn name_check_record(
        &self,
        ns: NamespaceId,
        check: [u8; 32],
    ) -> Result<(), PersistentStoreError>;

    /// Resolve `(namespace_id, name)` → `composition_id`. Returns
    /// `None` if no composition is bound to that name in the namespace.
    fn name_lookup(
        &self,
        ns: NamespaceId,
        name: &NameToken,
    ) -> Result<Option<CompositionId>, PersistentStoreError>;

    /// Reverse lookup: `composition_id` → `(namespace_id, name)`.
    /// Returns `None` if the composition was created without a name
    /// (internal / NFS path) or has been unbound.
    fn name_for(
        &self,
        id: CompositionId,
    ) -> Result<Option<(NamespaceId, SealedName)>, PersistentStoreError>;

    /// Bind `name` to `id` in `ns`. Overwrites any existing binding
    /// (S3 PUT-overwrite semantics — the caller is responsible for
    /// having checked conditional headers like `If-None-Match: *`
    /// before calling this).
    ///
    /// Cross-surface seq contract (ADR-047 MF-1 / MF-9): plain
    /// `name_insert` is the sync surface path (POSIX / NFS / FUSE
    /// plus the gateway's own atomic create-then-name). It binds
    /// unconditionally and clears any stored perspective seq for the
    /// name — sync writes are Raft-commit-order authoritative and
    /// the next async write (with `Some(seq)`) wins the LWW guard
    /// against `None` (we treat `None` as `-∞`). The asynchronous
    /// (decoupled-ack) producer uses [`Self::name_insert_with_seq`]
    /// which applies the seq guard.
    fn name_insert(
        &self,
        ns: NamespaceId,
        name: SealedName,
        id: CompositionId,
    ) -> Result<(), PersistentStoreError>;

    /// Bind `name` to `id` in `ns` with an ingress-assigned
    /// [`PerspectiveSeq`] (ADR-047 MF-1 / MF-9 LWW guard).
    ///
    /// `incoming = None` is treated as **sync surface** and binds
    /// unconditionally, identical to plain [`Self::name_insert`].
    ///
    /// `incoming = Some(seq)` is treated as **async surface** and
    /// binds iff `Some(seq) >= stored_seq` per the per-name LWW
    /// guard (`None < Some(_)` is the cross-surface ordering: a
    /// stored `None` from a prior sync write **always loses** to an
    /// incoming async seq — last-writer-wins, where the sync write
    /// "landed at unspecified time" and the async write has a
    /// real HLC). If the incoming seq is strictly older than the
    /// stored one, the bind is a no-op (the durable state is
    /// already the LWW winner).
    ///
    /// Returns `Ok(true)` when the bind happened, `Ok(false)` when
    /// the seq guard skipped it (the stored seq was strictly newer).
    ///
    /// Default implementation: reads the stored seq, applies the
    /// rule, and calls into [`Self::name_insert`] + records the new
    /// seq via [`Self::name_seq_record`]. Persistent backends MAY
    /// override to fold the lookup + write into one batch.
    fn name_insert_with_seq(
        &self,
        ns: NamespaceId,
        name: SealedName,
        id: CompositionId,
        incoming: Option<PerspectiveSeq>,
    ) -> Result<bool, PersistentStoreError> {
        let token = name.token;
        let stored = self.name_seq_lookup(ns, &token)?;
        if !lww_accepts_bind(stored, incoming) {
            return Ok(false);
        }
        self.name_insert(ns, name, id)?;
        self.name_seq_record(ns, token, incoming)?;
        Ok(true)
    }

    /// Read the perspective seq stored alongside `(ns, name)`.
    /// Returns `None` when no binding exists OR when the existing
    /// binding has no recorded seq (sync-bound: a write that landed
    /// through the synchronous gateway path, or one whose stamp was
    /// cleared by a sync overwrite). Per the LWW rule a stored `None`
    /// is treated as `-∞`, so any incoming `Some(_)` wins.
    fn name_seq_lookup(
        &self,
        ns: NamespaceId,
        name: &NameToken,
    ) -> Result<Option<PerspectiveSeq>, PersistentStoreError>;

    /// Record (or clear) the perspective seq for `(ns, name)`. Called
    /// from [`Self::name_insert_with_seq`] after the bind succeeds. A
    /// `seq = None` argument CLEARS the recorded seq for the name —
    /// the sync-surface "raft commit order is authoritative" stamp.
    fn name_seq_record(
        &self,
        ns: NamespaceId,
        name: NameToken,
        seq: Option<PerspectiveSeq>,
    ) -> Result<(), PersistentStoreError>;

    /// Atomic create-then-name. Stores `comp` AND binds `(ns, name)`
    /// → `comp.id` in a single backend batch — one journal-mutex
    /// acquisition + one fsync instead of two. The persistent
    /// backend MUST commit both atomically (no observable state
    /// where the composition exists but the name is missing, or
    /// vice versa).
    ///
    /// Caller MUST guarantee `comp.id` is freshly minted (never
    /// previously bound to a name); the backend skips the read of its
    /// name on that basis.
    ///
    /// Default implementation: sequential `put` + `name_insert`.
    fn put_with_name(
        &self,
        comp: Composition,
        ns: NamespaceId,
        name: SealedName,
    ) -> Result<(), PersistentStoreError> {
        let id = comp.id;
        self.put(comp)?;
        self.name_insert(ns, name, id)
    }

    /// Where `file` is now, as of one instant. A file is called after its
    /// first object, and what takes its name is its next version; a rename
    /// takes it along. `None`: it never was, or it ended with its name.
    fn file_lookup(&self, file: CompositionId) -> Result<Option<FileNow>, PersistentStoreError>;

    /// What has `name`: the object and the file it is a version of.
    fn file_named(
        &self,
        ns: NamespaceId,
        name: &NameToken,
    ) -> Result<Option<(CompositionId, CompositionId)>, PersistentStoreError>;

    /// Unbind `name` in `ns`. Returns `true` if a binding existed.
    ///
    /// **Cross-surface seq contract:** plain `name_remove` is the
    /// **sync surface** (POSIX / NFS / FUSE DELETE) path — unbinds
    /// unconditionally and clears any stored seq. The asynchronous
    /// (decoupled-ack) hydrator path uses
    /// [`Self::name_remove_with_seq`] which applies the LWW guard
    /// (an older-seq Delete must not unbind a newer-seq Create's
    /// binding).
    fn name_remove(&self, ns: NamespaceId, name: &NameToken) -> Result<bool, PersistentStoreError>;

    /// Unbind `name` in `ns` with an ingress-assigned
    /// [`PerspectiveSeq`] guard. Same cross-surface rule as
    /// [`Self::name_insert_with_seq`]: `incoming = None` is sync
    /// (unconditional unbind), `incoming = Some(seq)` is async and
    /// only unbinds iff `Some(seq) >= stored_seq` (treating stored
    /// `None` as `-∞`).
    ///
    /// Returns `Ok(true)` when the unbind happened, `Ok(false)`
    /// when the seq guard skipped it.
    ///
    /// Default implementation: read stored seq, apply rule, call
    /// [`Self::name_remove`] + clear via [`Self::name_seq_record`].
    fn name_remove_with_seq(
        &self,
        ns: NamespaceId,
        name: &NameToken,
        incoming: Option<PerspectiveSeq>,
    ) -> Result<bool, PersistentStoreError> {
        let stored = self.name_seq_lookup(ns, name)?;
        if !lww_accepts_bind(stored, incoming) {
            return Ok(false);
        }
        let removed = self.name_remove(ns, name)?;
        // Clear the seq row even when the binding row was absent —
        // keeps the two indexes consistent on a stale unbind replay.
        self.name_seq_record(ns, *name, None)?;
        Ok(removed)
    }

    /// What has each of `names` in `ns`, all from one instant, and what is not
    /// applied here at that instant (ADR-059 D7): of the positions that these rows
    /// or `seen` name, and of the cuts by which one of `shards`, all that the
    /// namespace has, gave rows to another one that is here.
    ///
    /// # Errors
    /// A backend read or decode failure, also if a name leads to no row: whoever
    /// asks must not take a directory for none.
    fn rows_named(
        &self,
        ns: NamespaceId,
        names: &[NameToken],
        seen: &JudgedBy,
        shards: &[ShardId],
    ) -> Result<NamedRows, PersistentStoreError>;

    /// The same of all the names in `ns` that `wanted` says yes to: it is given each
    /// of them once, and the rows are in the order in which it was.
    fn rows_wanted(
        &self,
        ns: NamespaceId,
        wanted: &mut dyn FnMut(SealedName) -> bool,
        seen: &JudgedBy,
        shards: &[ShardId],
    ) -> Result<NamedRows, PersistentStoreError>;

    /// Every `(name, object, file)` binding in a namespace, in no useful
    /// order: the store cannot read the names, so whoever opens them sorts
    /// and filters.
    fn name_list(
        &self,
        ns: NamespaceId,
    ) -> Result<Vec<(SealedName, CompositionId, CompositionId)>, PersistentStoreError>;

    // -- Hydrator meta state (ADR-040 §D5, §D5.1, §D6.3, I-CP1, I-CP6) --

    /// Highest delta sequence whose state has been durably applied
    /// for the given shard. The hydrator for that shard polls
    /// `read_deltas(from = last_applied_seq(shard) + 1, ...)`.
    ///
    /// Per-shard: each Raft shard has its own sequence space, so the
    /// "high water mark" must be keyed by shard. A new shard returns
    /// `SequenceNumber(0)` until its first hydration batch commits.
    fn last_applied_seq(&self, shard_id: ShardId) -> Result<SequenceNumber, PersistentStoreError>;

    /// Per-stuck-delta retry counter (I-1 / N-1 closure), keyed by
    /// shard. Returns `(stuck_at_seq, retries)` if a delta is
    /// currently being retried on that shard; `None` once it
    /// succeeds or is promoted to a permanent skip. Persisted in
    /// the same backend batch as `last_applied_seq` so a crash-loop
    /// accumulates retries reliably across restarts.
    fn stuck_state(
        &self,
        shard_id: ShardId,
    ) -> Result<Option<(SequenceNumber, u32)>, PersistentStoreError>;

    /// Halt-mode flag, **per-shard** (I-CP5b, amended 2026-05-19 for
    /// issue #87 PR-2). When `true` for a given shard, the gateway
    /// returns 503 for composition lookups whose `composition_id` maps
    /// to that shard, instead of 404. Halts on other shards are
    /// independent — reads of unrelated shards' compositions
    /// continue normally. The hydrator sets it for one shard when
    /// §D6.3's gap-detection rule fires on that shard.
    ///
    /// Before PR-2 this was a single node-global bool. Production
    /// incident 2026-05-19 (issue #87) demonstrated that the
    /// node-wide blast amplified a per-shard transient into a
    /// cluster-wide read 503; per-shard scoping bounds the
    /// blast-radius to the actually-affected shard.
    fn halted(&self, shard_id: ShardId) -> Result<bool, PersistentStoreError>;

    /// True iff any shard on this node is currently halted.
    ///
    /// Used by the gateway's read-path 503 short-circuit, which fires
    /// only on lookup-miss (`guard.get(composition_id)` returned
    /// `NotFound`). At that point the gateway doesn't know which shard
    /// the missing composition belongs to — composition records are
    /// keyed by `CompositionId` (a `UUIDv4`, not derived from a routable
    /// key) and don't carry a `shard_id` field. Per-composition shard
    /// resolution would require a data-model change (adding `shard_id`
    /// to `Composition`, snapshot-format bump, migration) whose cost
    /// exceeds the residual blast-radius savings now that the trip
    /// predicate (I-CP5) requires positive compaction evidence.
    ///
    /// New code that has `shard_id` in scope (the hydrator, the
    /// per-shard `/cluster/shards/{id}/leader` health endpoint) should
    /// use the shard-scoped [`halted`] accessor directly. `halted_any`
    /// is intentionally the gateway's coarse signal; the per-shard
    /// storage layout (I-CP5b) still bounds the durable halt state.
    fn halted_any(&self) -> Result<bool, PersistentStoreError>;

    /// Apply a hydrator batch atomically. The persistent backend
    /// commits all inserts + removes + meta updates in a single
    /// atomic batch (I-CP1). `batch.shard_id` scopes the
    /// `last_applied_seq` / `stuck_state` meta updates.
    fn apply_hydration_batch(&self, batch: HydrationBatch) -> Result<(), PersistentStoreError>;

    /// The namespaces recorded by [`HydrationBatch::namespaces`], each as
    /// its latest `NamespaceCreate` delta left it (ADR-040 §D11).
    ///
    /// # Errors
    /// A backend read or decode failure.
    fn namespaces(&self) -> Result<Vec<Namespace>, PersistentStoreError>;

    /// ADR-040 §D6.2: the shard base `(κ_p, p)` for `shard_id`, read
    /// consistently: every composition row whose last hydrated write came
    /// from `shard_id`'s log, the name binding of each, and `p`, the
    /// shard's `last_applied_seq`, all as of one instant.
    fn export_shard_base(&self, shard_id: ShardId) -> Result<ShardBase, PersistentStoreError>;

    /// ADR-040 §D6.2: install a shard base atomically. In one batch: drop
    /// every row attributed to `base.shard_id`, insert the base's rows
    /// (skipping any row attributed to another shard), set
    /// `last_applied_seq = base.last_applied`, and clear the shard's
    /// stuck state and halt flag. The caller decides whether the base
    /// may be installed (it closes the gap and does not regress).
    ///
    /// `born` are the splits the shard comes from. The rows are newer than
    /// what the logs of those shards say up to the cut, so from now on their
    /// [`Self::base_from`] is the cut, in the same batch. All that a shard has
    /// that was merged into this one is older too, and goes.
    fn install_shard_base(
        &self,
        base: ShardBase,
        born: &[Born],
    ) -> Result<(), PersistentStoreError>;

    /// The log of the shard is gone from the cluster (ADR-034 §2b). If this node has not come to
    /// its end, drop what it has of it, and its position: that can have rows of a part which
    /// the shard gave away further on, and those come with a base of that part.
    ///
    /// # Errors
    /// A backend read, write or decode failure. Nothing has changed then.
    fn drop_closed(&self, shard_id: ShardId) -> Result<(), PersistentStoreError>;

    /// A position of the shard that only a base may bring it to, because a
    /// shard that comes from it is already behind it here. 0 if there is none.
    ///
    /// # Errors
    /// A backend read or decode failure.
    fn base_from(&self, shard_id: ShardId) -> Result<SequenceNumber, PersistentStoreError>;

    /// From now on only a base from `from` or later may bring the shard on.
    ///
    /// # Errors
    /// A backend read, write or decode failure.
    fn need_base(
        &self,
        shard_id: ShardId,
        from: SequenceNumber,
    ) -> Result<(), PersistentStoreError>;

    /// ADR-033 §3a: a split gives the rows of a part of a shard to another one,
    /// atomically and with the positions of both. The hydrator of `part.from`
    /// calls it at the cut. In a merge (ADR-034 §2a) that only notes that all
    /// rows will go, and the hydrator of `part.to` calls it again for them, at
    /// the join. Once it is done, it only makes sure that it is durable.
    ///
    /// # Errors
    /// A backend read, write or decode failure. Nothing has changed then.
    fn give_rows(&self, part: &GivenPart) -> Result<(), PersistentStoreError>;

    /// The parts that the shard gave away, as of its position here.
    ///
    /// # Errors
    /// A backend read or decode failure.
    fn given(&self, shard_id: ShardId) -> Result<Vec<GivenPart>, PersistentStoreError>;

    /// The shard whose log last wrote the row. `None`: there is no row, or no
    /// log wrote it.
    ///
    /// # Errors
    /// A backend read or decode failure.
    fn owner_of(&self, id: CompositionId) -> Result<Option<ShardId>, PersistentStoreError>;

    /// The rows that are marked as replaced (ADR-040 §D12), by their ids: at most so many, from
    /// the one behind `after`. Not those that are [`Self::set_aside`].
    ///
    /// # Errors
    /// A backend read failure.
    fn replaced(
        &self,
        after: Option<CompositionId>,
        at_most: usize,
    ) -> Result<Vec<CompositionId>, PersistentStoreError>;

    /// These rows, which are marked as replaced, stay for long (ADR-010, T6).
    ///
    /// # Errors
    /// A backend read or write failure.
    fn set_aside(&self, ids: &[CompositionId]) -> Result<(), PersistentStoreError>;

    /// Of those the ones that are over since `until_ms` or earlier, and since when: the first
    /// ones first, at most so many, from the one behind `after`. A row can have left meanwhile.
    ///
    /// # Errors
    /// A backend read failure.
    fn aside(
        &self,
        until_ms: u64,
        after: Option<(u64, CompositionId)>,
        at_most: usize,
    ) -> Result<Vec<(u64, CompositionId)>, PersistentStoreError>;

    /// What [`Self::aside`] told has no row any more.
    ///
    /// # Errors
    /// A backend write failure.
    fn not_aside(&self, ended_ms: u64, id: CompositionId) -> Result<(), PersistentStoreError>;

    /// The store as it is now, for as long as the answer is held (`I-V4`). It has every
    /// batch as a whole or not at all.
    ///
    /// # Errors
    /// A backend read failure.
    fn freeze(&self) -> Result<Arc<dyn Frozen>, PersistentStoreError>;

    /// What the objects of `ns` add up to.
    ///
    /// # Errors
    /// A backend read failure.
    fn counts(&self, ns: NamespaceId) -> Result<Counts, PersistentStoreError>;

    /// Go through all rows, correct the numbers that [`Self::counts`] tells, and say which
    /// were wrong, and by how much. `rest` is called after each thousand rows, and says
    /// whether to go on; else nothing is corrected. Batches may be applied meanwhile.
    ///
    /// # Errors
    /// A backend failure; nothing was corrected then.
    fn count_anew(
        &self,
        rest: &dyn Fn() -> bool,
    ) -> Result<Vec<(NamespaceId, Counts)>, PersistentStoreError>;

    /// Whether `ns` may have directories. An object PUT asks this before it
    /// looks its name up, which it does not pay for where only S3 writes.
    fn may_have_directories(&self, ns: NamespaceId) -> Result<bool, PersistentStoreError>;

    /// Whether somebody used `ns` as a file system, as far as this store knows: it had a
    /// directory, a file that was written again in place, or a rename. A split would make
    /// renames fail there (`I-L8`; ADR-033 §3b).
    ///
    /// # Errors
    /// A backend read failure.
    fn used_as_files(&self, ns: NamespaceId) -> Result<bool, PersistentStoreError>;
}

/// One name binding carried by a [`ShardBase`]:
/// `(namespace, name, composition, its file, perspective seq stamp)`.
pub type BaseName = (
    NamespaceId,
    SealedName,
    CompositionId,
    CompositionId,
    Option<PerspectiveSeq>,
);

/// A shard base `(κ_p, p)` (ADR-040 §D6.2, `theorem.md` D4): the
/// composition rows a shard's log produced up to `last_applied`, which is
/// what a replica needs once the log below it is pruned.
#[derive(Debug, Clone)]
pub struct ShardBase {
    /// The log shard this base belongs to.
    pub shard_id: ShardId,
    /// `p`: the position the rows reflect. The receiver resumes at `p + 1`.
    pub last_applied: SequenceNumber,
    /// The composition rows attributed to the shard.
    pub compositions: Vec<Composition>,
    /// The name binding of each row that has one.
    pub names: Vec<BaseName>,
    /// The key check of each namespace in `names` (I-L7). A receiver whose
    /// own check differs refuses the base.
    pub name_checks: Vec<(NamespaceId, [u8; 32])>,
    /// The namespaces the shard's log recorded (§D11): their deltas are
    /// pruned with the rest.
    pub namespaces: Vec<Namespace>,
    /// The parts that the shard gave away up to `last_applied`.
    pub given: Vec<GivenPart>,
    /// See [`HydrationBatch::gone`], for all that is applied.
    pub gone: JudgedBy,
}

/// What a cut gives to another shard (ADR-033 §3a).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GivenPart {
    /// The shard that is split.
    pub from: ShardId,
    /// The new one.
    pub to: ShardId,
    /// The first key of the part.
    pub start: [u8; 32],
    /// The first key behind it.
    pub end: [u8; 32],
    /// The position of the cut.
    pub cut: SequenceNumber,
    /// The position of the new shard that has the rows: the cut too, or that of
    /// the join. `None`: they are still to come from the old one.
    pub at: Option<SequenceNumber>,
}

impl GivenPart {
    /// All that a shard has, for the one it is merged into. Its range does not
    /// matter: no row has a key outside it.
    pub(crate) fn whole(
        from: ShardId,
        to: ShardId,
        cut: SequenceNumber,
        at: Option<SequenceNumber>,
    ) -> Self {
        Self {
            from,
            to,
            start: [0; 32],
            end: [0xff; 32],
            cut,
            at,
        }
    }

    /// Whether it is [`Self::whole`]. What a split gives begins at its midpoint.
    pub(crate) fn is_whole(&self) -> bool {
        self.start == [0; 32]
    }

    /// The positions that change with this, if the old shard is at `here`.
    pub(crate) fn moves(
        &self,
        here: SequenceNumber,
    ) -> impl Iterator<Item = (ShardId, SequenceNumber)> {
        let from = (here < self.cut).then_some((self.from, self.cut));
        from.into_iter().chain(self.at.map(|at| (self.to, at)))
    }

    /// What the cut makes of a row of the old shard, and whether that goes to
    /// the new one. `None`: it stays as it is. A row goes by its name if it has
    /// one, because what is said about it later goes by that too. For the same
    /// reason a row that stays gets its name's key: it may have been made under
    /// a name whose key is the new shard's.
    pub(crate) fn after(
        &self,
        row: &Composition,
        name: Option<NameToken>,
    ) -> Option<(Composition, bool)> {
        let key = name.map_or(row.hashed_key, |token| token.0);
        let goes = key_in_shard_range_bytes32(&key, &self.start, &self.end);
        let refs_in = if goes {
            row.refs_in.or(Some(self.from))
        } else {
            row.refs_in
        };
        (goes || key != row.hashed_key).then(|| {
            let row = Composition {
                hashed_key: key,
                refs_in,
                ..row.clone()
            };
            (row, goes)
        })
    }
}

/// Note `part` among the parts that its shard has given. `false` if it is
/// there as it is.
pub(crate) fn note_given(given: &mut Vec<GivenPart>, part: GivenPart) -> bool {
    match given.iter_mut().find(|g| g.cut == part.cut) {
        Some(known) if *known == part => return false,
        Some(known) => *known = part,
        None => given.push(part),
    }
    true
}

/// What a shard has given once a base of it is installed that says `base`, on a
/// node that knew `here`. `true`: the base has rows that another shard took over
/// here already.
pub(crate) fn given_with(here: &[GivenPart], base: &mut [GivenPart]) -> bool {
    let mut stale = false;
    for part in base.iter_mut().filter(|part| part.at.is_none()) {
        let mut taken = here.iter().filter(|g| g.cut == part.cut);
        part.at = taken.find_map(|g| g.at);
        stale |= part.at.is_some();
    }
    stale
}

/// Whether the shard that gave these parts was merged into another one, and is at its end here.
pub(crate) fn gave_all(given: &[GivenPart]) -> bool {
    given.iter().any(GivenPart::is_whole)
}

/// The shards in the line of `base`'s shard whose parts it has.
pub(crate) fn line_up_to(
    base: SequenceNumber,
    born: &[Born],
) -> impl Iterator<Item = &Born> + Clone {
    born.iter().filter(move |b| b.at <= base)
}

/// The file of an object once it takes a name (I-V2). `own` is the one it
/// starts if it goes on with none, `moved` the one it brings along from another
/// name, and `there` the one that has the name now. Every backend and the
/// hydrator ask here, or replicas diverge.
pub(crate) fn file_taken(
    own: CompositionId,
    moved: Option<CompositionId>,
    there: Option<CompositionId>,
) -> CompositionId {
    moved.or(there).unwrap_or(own)
}

/// What [`CompositionStorage::file_lookup`] finds.
#[derive(Debug, Clone)]
pub struct FileNow {
    /// Namespace of the name.
    pub ns: NamespaceId,
    /// The file's name.
    pub name: SealedName,
    /// The object that has it.
    pub object: Composition,
}

/// Whether only somebody who uses the namespace as a file system makes such a row: a directory
/// or a link, or a file that was made with a verifier, as NFS and a mount do.
pub(crate) fn of_a_file_system(node: &crate::node::Node) -> bool {
    !node.is_file() || node.verifier.is_some()
}

/// Whether a row that has `name` got that by a rename: a row's key is of the name it was made
/// with, until a cut gives it the one it has.
pub(crate) fn renamed(row: &Composition, name: &NameToken) -> bool {
    row.hashed_key != [0; 32] && row.hashed_key != name.0
}

/// One change to the name index, from one delta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameOp {
    /// A Create delta that carries a name (S3 PUT path). Followers replay
    /// these so GET-by-key and LIST work uniformly across nodes.
    ///
    /// `seq` is the ingress [`PerspectiveSeq`] from the payload (ADR-047
    /// MF-1 / MF-9). `Some` engages the per-name LWW guard
    /// ([`lww_accepts_bind`]); `None` (sync surfaces) binds unconditionally.
    ///
    /// An object that has a name takes its file along to the new one, and the
    /// file that was there ends. For one without a name `file` says.
    Bind {
        /// Namespace of the name.
        ns: NamespaceId,
        /// The name.
        name: SealedName,
        /// The composition it resolves to.
        id: CompositionId,
        /// The file it starts, if it goes on with none.
        file: CompositionId,
        /// Ingress sequence, if the write was asynchronous.
        seq: Option<PerspectiveSeq>,
    },
    /// A Delete delta: drop the name this composition holds, if it still
    /// holds one. A name since taken by another composition is untouched,
    /// so no sequence is needed.
    Unbind(CompositionId),
}

/// One hydrator-poll's worth of state changes. Applied atomically by
/// `apply_hydration_batch`.
#[derive(Debug)]
pub struct HydrationBatch {
    /// Which shard's hydrator produced this batch. Scopes the
    /// `new_last_applied_seq` + `stuck_state` meta updates so
    /// per-shard hydrators don't stomp on each other's high-water
    /// marks (ADR-040, multi-shard hydrator extension).
    pub shard_id: ShardId,
    /// Compositions to insert (Create deltas) or replace (Update
    /// deltas — Update applies as a `put` since the new
    /// `Composition` already has the bumped `version` and updated
    /// `chunks`/`size`).
    pub puts: Vec<Composition>,
    /// Composition ids to remove (Delete deltas). Rows only: each needs a
    /// [`NameOp::Unbind`] too, or its name outlives it.
    pub removes: Vec<CompositionId>,
    /// Rows whose Create delta found them already present, because this
    /// node wrote them first. Nothing to insert, but the row is attributed
    /// to `shard_id` like one from `puts`; without that the shard base
    /// leaves the object out (ADR-040 §D6.2). Disjoint from `removes`.
    pub owned: Vec<CompositionId>,
    /// Changes to the name index, in log order. Order matters: a key can be
    /// deleted and written again within one batch.
    pub name_ops: Vec<NameOp>,
    /// Namespaces to record, from `NamespaceCreate` deltas (ADR-040
    /// §D11). In the same batch as `new_last_applied_seq`, because the
    /// delta is not replayed once that has moved past it.
    pub namespaces: Vec<Namespace>,
    /// Advance `last_applied_seq` to this value. Always set; the
    /// hydrator never commits a batch without advancing.
    pub new_last_applied_seq: SequenceNumber,
    /// Update the stuck-state. `Some(Some(_))` sets a new value,
    /// `Some(None)` clears it, `None` leaves it unchanged.
    pub stuck_state: Option<Option<(SequenceNumber, u32)>>,
    /// Update the halt flag. `None` leaves it unchanged.
    pub halted: Option<bool>,
    /// ADR-048 — chunk IDs migrated to a slab in this batch. The
    /// commit hook (gateway-side eviction sink) decrements the local
    /// chunk store's refcount on each; when refcount hits zero the
    /// chunk-GC sweep reclaims the bytes (I-SE4). Empty on every
    /// pre-ADR-048 batch.
    pub migrated_chunk_evictions: Vec<kiseki_common::ids::ChunkId>,
    /// What the removals of directories in this batch were judged by, and their
    /// renames. A directory shuts people out of what is below it, and that can be in
    /// other shards. Its row says how much of them has to be there, and when the row
    /// is gone, this does (ADR-059 D7).
    pub gone: JudgedBy,
    /// The namespaces that an entry of this batch used as a file system. See
    /// [`CompositionStorage::used_as_files`].
    pub as_files: Vec<NamespaceId>,
}

/// A name leads to an object that has no row.
pub(super) fn no_row() -> PersistentStoreError {
    PersistentStoreError::Decode("a name leads to no row".into())
}

/// What has some names at one instant ([`CompositionStorage::rows_named`]).
#[derive(Clone, Debug, Default)]
pub struct NamedRows {
    /// For each name, in their order, the file that has it and its object.
    pub rows: Vec<Option<(CompositionId, Composition)>>,
    /// The positions that this node would have to have applied, and has not.
    pub behind: JudgedBy,
    /// Up to where the shards that were asked about are applied.
    pub seen: JudgedBy,
}

/// The state of the store at the instant of a look.
pub(crate) trait Instant {
    /// Up to where the shard's log is applied, and the cut before which its rows must
    /// not be used, if there is one.
    fn applied(
        &self,
        shard: ShardId,
    ) -> Result<(SequenceNumber, Option<SequenceNumber>), PersistentStoreError>;

    /// What the shard has given away.
    fn given(&self, shard: ShardId) -> Result<Vec<GivenPart>, PersistentStoreError>;

    /// What the removals of the shard's directories were judged by.
    fn gone(&self, shard: ShardId) -> Result<JudgedBy, PersistentStoreError>;

    /// What this node has not applied yet of all that `shard` had at `at`. The shard
    /// may have given some of it away since, and one that was merged into another
    /// comes to `at` here only if its own log did: a base of the other one brings
    /// all of it (ADR-059 D7).
    fn missing(
        &self,
        shard: ShardId,
        at: SequenceNumber,
    ) -> Result<Option<(ShardId, SequenceNumber)>, PersistentStoreError> {
        let given = self.given(shard)?;
        let taken = |part: &GivenPart| part.is_whole() && part.at.is_some() && part.cut >= at;
        if self.applied(shard)?.0 < at && !given.iter().any(taken) {
            return Ok(Some((shard, at)));
        }
        for part in &given {
            if let Some(there) = part.at {
                if let Some(missing) = self.missing(part.to, there)? {
                    return Ok(Some(missing));
                }
            }
        }
        Ok(None)
    }
}

impl NamedRows {
    /// `rows` are from the same instant as `state`.
    pub(crate) fn of(
        rows: Vec<Option<(CompositionId, Composition)>>,
        seen: &JudgedBy,
        shards: &[ShardId],
        state: &impl Instant,
    ) -> Result<Self, PersistentStoreError> {
        let mut asked = seen.clone();
        for (_, row) in rows.iter().flatten() {
            asked.and(&row.node.judged_by);
        }
        // The rows that a new shard has here were next to later ones of the old
        // shard than this node has, and do not say so.
        let mut applied = Vec::with_capacity(shards.len());
        let mut asking = shards.to_vec();
        let mut next = 0;
        while let Some(&shard) = asking.get(next) {
            next += 1;
            // Whoever asks may not have heard of a split that this node has applied.
            for part in state.given(shard)? {
                if !asking.contains(&part.to) {
                    asking.push(part.to);
                }
            }
            let (at, cut) = state.applied(shard)?;
            applied.push((shard, at));
            let cut = cut.unwrap_or(SequenceNumber(0));
            asked.and(&JudgedBy::of([(shard, cut)]));
            asked.and(&state.gone(shard)?);
        }
        let mut behind = Vec::new();
        for &(shard, at) in asked.positions() {
            behind.extend(state.missing(shard, at)?);
        }
        Ok(Self {
            rows,
            behind: JudgedBy::of(behind),
            seen: JudgedBy::of(applied),
        })
    }
}

impl HydrationBatch {
    /// Empty batch advancing the named shard's `last_applied_seq` to
    /// the given value, clearing stuck state. Used when every delta
    /// in the poll applied cleanly.
    #[must_use]
    pub fn advance(shard_id: ShardId, new_last_applied_seq: SequenceNumber) -> Self {
        Self {
            shard_id,
            puts: Vec::new(),
            removes: Vec::new(),
            owned: Vec::new(),
            name_ops: Vec::new(),
            namespaces: Vec::new(),
            new_last_applied_seq,
            stuck_state: Some(None),
            halted: None,
            migrated_chunk_evictions: Vec::new(),
            gone: JudgedBy::default(),
            as_files: Vec::new(),
        }
    }

    /// True if the batch has any data changes (vs. just meta updates).
    #[must_use]
    pub fn has_data_changes(&self) -> bool {
        !self.puts.is_empty() || !self.removes.is_empty() || !self.name_ops.is_empty()
    }
}

// ---------------------------------------------------------------------------
// In-memory backend — HashMap + plain fields. Bit-compatible with the
// pre-ADR-040 CompositionStore behavior.
// ---------------------------------------------------------------------------

pub(super) type NameRowKey = (NamespaceId, NameToken);

/// The file an object starts where no log says it: its own, or a new one if
/// that is `elsewhere`.
pub(super) fn own_file(id: CompositionId, elsewhere: bool) -> CompositionId {
    if elsewhere {
        return CompositionId(uuid::Uuid::new_v4());
    }
    id
}

/// The name index in memory: one row per name, and what leads to it.
#[derive(Default)]
struct NameMaps {
    /// Name → its object, its file and the sealed name.
    rows: HashMap<NameRowKey, NameRow>,
    /// Object → its name. One without a name has no entry.
    of: HashMap<CompositionId, NameRowKey>,
    /// File → its name, if another than its first object has it now.
    files: HashMap<CompositionId, NameRowKey>,
    /// ADR-047 MF-1: per-name perspective-seq stamp for the LWW guard. None:
    /// a write without one bound the name last.
    seqs: HashMap<NameRowKey, PerspectiveSeq>,
}

impl NameMaps {
    /// Bind `name` to `id`, by the rules of [`NameOp::Bind`]. Every backend
    /// decides alike, or replicas diverge.
    fn bind(
        &mut self,
        ns: NamespaceId,
        name: SealedName,
        id: CompositionId,
        file: CompositionId,
        seq: Option<PerspectiveSeq>,
    ) -> bool {
        let key = (ns, name.token);
        if !lww_accepts_bind(self.seqs.get(&key).copied(), seq) {
            return false;
        }
        let there = self.rows.get(&key).map(|row| row.file);
        let moved = self.of.get(&id).filter(|old| **old != key).copied();
        let moved_row = moved.and_then(|old| self.rows.remove(&old));
        let file = file_taken(file, moved_row.map(|row| row.file), there);
        if let Some(old) = moved {
            self.seqs.remove(&old);
        }
        self.place(ns, name, id, file, seq);
        true
    }

    /// Write the row, over whatever has the name.
    fn place(
        &mut self,
        ns: NamespaceId,
        name: SealedName,
        id: CompositionId,
        file: CompositionId,
        seq: Option<PerspectiveSeq>,
    ) {
        let key = (ns, name.token);
        let sealed = name.sealed;
        if let Some(replaced) = self.rows.insert(key, NameRow { id, file, sealed }) {
            self.of.remove(&replaced.id);
            self.files.remove(&replaced.file);
        }
        self.of.insert(id, key);
        if file == id {
            self.files.remove(&file);
        } else {
            self.files.insert(file, key);
        }
        match seq {
            Some(seq) => self.seqs.insert(key, seq),
            None => self.seqs.remove(&key),
        };
    }

    fn unbind(&mut self, key: &NameRowKey) -> bool {
        self.seqs.remove(key);
        let Some(row) = self.rows.remove(key) else {
            return false;
        };
        self.of.remove(&row.id);
        self.files.remove(&row.file);
        true
    }

    /// Drop the name that `id` holds, if it still holds one.
    fn unbind_object(&mut self, id: CompositionId) {
        if let Some(key) = self.of.get(&id).copied() {
            self.unbind(&key);
        }
    }
}

/// In-memory `CompositionStorage` for tests and single-node clusters.
///
/// All fields use interior mutability so the `CompositionStorage`
/// trait can take `&self` on writes (the persistent fjall backend
/// natively supports `&self` thanks to fjall's internal journal
/// mutex; the in-memory backend mirrors that contract via
/// `parking_lot::Mutex` here).
pub struct MemoryStorage {
    compositions: parking_lot::Mutex<HashMap<CompositionId, Composition>>,
    names: parking_lot::Mutex<NameMaps>,
    /// See [`CompositionStorage::set_aside`].
    aside: parking_lot::Mutex<std::collections::HashSet<CompositionId>>,
    /// Set with the first directory, in any namespace.
    directories: std::sync::atomic::AtomicBool,
    /// See [`CompositionStorage::used_as_files`].
    as_files: parking_lot::Mutex<std::collections::HashSet<NamespaceId>>,
    /// Per-namespace key check (I-L7).
    name_checks: parking_lot::Mutex<HashMap<NamespaceId, [u8; 32]>>,
    /// Per-shard last-applied sequence. Multi-shard hydrators write
    /// disjoint keys.
    last_applied_seq: parking_lot::Mutex<HashMap<ShardId, SequenceNumber>>,
    /// Per-shard stuck-delta retry counter.
    stuck_state: parking_lot::Mutex<HashMap<ShardId, Option<(SequenceNumber, u32)>>>,
    /// Halt flag is **per-shard** (I-CP5b, issue #87 PR-2). A shard
    /// not present in the map is treated as not-halted.
    halted: parking_lot::Mutex<HashMap<ShardId, bool>>,
    /// See [`CompositionStorage::given`].
    given: parking_lot::Mutex<HashMap<ShardId, Vec<GivenPart>>>,
    /// See [`HydrationBatch::gone`].
    gone: parking_lot::Mutex<HashMap<ShardId, JudgedBy>>,
    /// See [`CompositionStorage::base_from`].
    base_from: parking_lot::Mutex<HashMap<ShardId, SequenceNumber>>,
    /// ADR-040 §D6.2: the log shard whose hydrator last wrote each row.
    owner: parking_lot::Mutex<HashMap<CompositionId, ShardId>>,
    /// ADR-040 §D11: namespaces recorded from the log.
    namespaces: parking_lot::Mutex<HashMap<NamespaceId, Namespace>>,
}

impl std::fmt::Debug for MemoryStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryStorage")
            .field("compositions_len", &self.compositions.lock().len())
            .field("names_len", &self.names.lock().rows.len())
            .finish_non_exhaustive()
    }
}

impl MemoryStorage {
    /// Construct an empty in-memory storage.
    #[must_use]
    pub fn new() -> Self {
        Self {
            aside: parking_lot::Mutex::default(),
            compositions: parking_lot::Mutex::new(HashMap::new()),
            names: parking_lot::Mutex::new(NameMaps::default()),
            directories: std::sync::atomic::AtomicBool::new(false),
            as_files: parking_lot::Mutex::default(),
            name_checks: parking_lot::Mutex::new(HashMap::new()),
            last_applied_seq: parking_lot::Mutex::new(HashMap::new()),
            stuck_state: parking_lot::Mutex::new(HashMap::new()),
            halted: parking_lot::Mutex::new(HashMap::new()),
            base_from: parking_lot::Mutex::new(HashMap::new()),
            given: parking_lot::Mutex::new(HashMap::new()),
            gone: parking_lot::Mutex::new(HashMap::new()),
            owner: parking_lot::Mutex::new(HashMap::new()),
            namespaces: parking_lot::Mutex::new(HashMap::new()),
        }
    }
}

impl Default for MemoryStorage {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryStorage {
    fn note(&self, comp: &Composition) {
        if comp.node.is_directory() {
            self.directories
                .store(true, std::sync::atomic::Ordering::Release);
        }
        if of_a_file_system(&comp.node) {
            self.as_files.lock().insert(comp.namespace_id);
        }
    }
}

/// Whoever has it holds the locks of a look.
struct InMemory<'a> {
    applied: &'a HashMap<ShardId, SequenceNumber>,
    base_from: &'a HashMap<ShardId, SequenceNumber>,
    store: &'a MemoryStorage,
}

impl Instant for InMemory<'_> {
    fn applied(
        &self,
        shard: ShardId,
    ) -> Result<(SequenceNumber, Option<SequenceNumber>), PersistentStoreError> {
        let applied = self.applied.get(&shard).copied();
        let cut = self.base_from.get(&shard).copied();
        Ok((applied.unwrap_or(SequenceNumber(0)), cut))
    }

    fn given(&self, shard: ShardId) -> Result<Vec<GivenPart>, PersistentStoreError> {
        CompositionStorage::given(self.store, shard)
    }

    fn gone(&self, shard: ShardId) -> Result<JudgedBy, PersistentStoreError> {
        let gone = self.store.gone.lock().get(&shard).cloned();
        Ok(gone.unwrap_or_default())
    }
}

impl CompositionStorage for MemoryStorage {
    fn counts(&self, ns: NamespaceId) -> Result<Counts, PersistentStoreError> {
        let rows = self.compositions.lock();
        let rows = rows.values().filter(|row| row.namespace_id == ns);
        Ok(rows.map(Counts::of).fold(Counts::default(), Counts::and))
    }

    fn count_anew(
        &self,
        _rest: &dyn Fn() -> bool,
    ) -> Result<Vec<(NamespaceId, Counts)>, PersistentStoreError> {
        // It counts each time that it is asked.
        Ok(Vec::new())
    }

    fn freeze(&self) -> Result<Arc<dyn Frozen>, PersistentStoreError> {
        // A batch holds the first of these from its first row to its position.
        let rows = self.compositions.lock();
        let names = self.names.lock();
        let owner = self.owner.lock();
        Ok(Arc::new(FrozenMemory {
            rows: rows.clone(),
            owner: owner.clone(),
            names: names.rows.clone(),
            names_of: names.of.clone(),
            applied: self.last_applied_seq.lock().clone(),
            base_from: self.base_from.lock().clone(),
            given: self.given.lock().clone(),
            gone: self.gone.lock().clone(),
        }))
    }

    fn get(&self, id: CompositionId) -> Result<Option<Composition>, PersistentStoreError> {
        Ok(self.compositions.lock().get(&id).cloned())
    }

    fn count(&self) -> Result<u64, PersistentStoreError> {
        Ok(self.compositions.lock().len() as u64)
    }

    fn list_in_namespace(&self, ns: NamespaceId) -> Result<Vec<Composition>, PersistentStoreError> {
        Ok(self
            .compositions
            .lock()
            .values()
            .filter(|c| c.namespace_id == ns)
            .cloned()
            .collect())
    }

    fn may_have_directories(&self, _ns: NamespaceId) -> Result<bool, PersistentStoreError> {
        Ok(self.directories.load(std::sync::atomic::Ordering::Acquire))
    }

    fn used_as_files(&self, ns: NamespaceId) -> Result<bool, PersistentStoreError> {
        Ok(self.as_files.lock().contains(&ns))
    }

    fn put(&self, comp: Composition) -> Result<(), PersistentStoreError> {
        self.note(&comp);
        self.compositions.lock().insert(comp.id, comp);
        Ok(())
    }

    fn remove(&self, id: CompositionId) -> Result<bool, PersistentStoreError> {
        // Drop the name binding when the composition goes away —
        // otherwise a future PUT to the same key would resolve to a
        // dangling composition_id.
        self.names.lock().unbind_object(id);
        Ok(self.compositions.lock().remove(&id).is_some())
    }

    fn name_check(&self, ns: NamespaceId) -> Result<Option<[u8; 32]>, PersistentStoreError> {
        Ok(self.name_checks.lock().get(&ns).copied())
    }

    fn name_check_record(
        &self,
        ns: NamespaceId,
        check: [u8; 32],
    ) -> Result<(), PersistentStoreError> {
        self.name_checks.lock().insert(ns, check);
        Ok(())
    }

    fn name_lookup(
        &self,
        ns: NamespaceId,
        name: &NameToken,
    ) -> Result<Option<CompositionId>, PersistentStoreError> {
        Ok(self.names.lock().rows.get(&(ns, *name)).map(|row| row.id))
    }

    fn name_for(
        &self,
        id: CompositionId,
    ) -> Result<Option<(NamespaceId, SealedName)>, PersistentStoreError> {
        let names = self.names.lock();
        let Some((ns, token)) = names.of.get(&id).copied() else {
            return Ok(None);
        };
        Ok(names.rows.get(&(ns, token)).map(|row| {
            let sealed = row.sealed.clone();
            (ns, SealedName { token, sealed })
        }))
    }

    fn file_lookup(&self, file: CompositionId) -> Result<Option<FileNow>, PersistentStoreError> {
        let compositions = self.compositions.lock();
        let names = self.names.lock();
        let Some((ns, token)) = names.files.get(&file).or_else(|| names.of.get(&file)) else {
            return Ok(None);
        };
        let row = names.rows.get(&(*ns, *token));
        Ok(row.filter(|row| row.file == file).and_then(|row| {
            let (token, sealed) = (*token, row.sealed.clone());
            Some(FileNow {
                ns: *ns,
                name: SealedName { token, sealed },
                object: compositions.get(&row.id)?.clone(),
            })
        }))
    }

    fn file_named(
        &self,
        ns: NamespaceId,
        name: &NameToken,
    ) -> Result<Option<(CompositionId, CompositionId)>, PersistentStoreError> {
        let names = self.names.lock();
        Ok(names.rows.get(&(ns, *name)).map(|row| (row.id, row.file)))
    }

    fn rows_named(
        &self,
        ns: NamespaceId,
        names: &[NameToken],
        seen: &JudgedBy,
        shards: &[ShardId],
    ) -> Result<NamedRows, PersistentStoreError> {
        // A batch holds the first of these from its first row to its position.
        let compositions = self.compositions.lock();
        let bound = self.names.lock();
        let applied = self.last_applied_seq.lock();
        let row = |name: &NameToken| {
            let Some(row) = bound.rows.get(&(ns, *name)) else {
                return Ok(None);
            };
            let object = compositions.get(&row.id).ok_or_else(no_row)?;
            Ok::<_, PersistentStoreError>(Some((row.file, object.clone())))
        };
        let rows = names.iter().map(row).collect::<Result<_, _>>()?;
        let base_from = self.base_from.lock();
        let state = InMemory {
            applied: &applied,
            base_from: &base_from,
            store: self,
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
        // As in `rows_named`.
        let compositions = self.compositions.lock();
        let bound = self.names.lock();
        let applied = self.last_applied_seq.lock();
        let mut rows = Vec::new();
        for (&(_, token), row) in bound.rows.iter().filter(|((n, _), _)| *n == ns) {
            let sealed = row.sealed.clone();
            if wanted(SealedName { token, sealed }) {
                let object = compositions.get(&row.id).ok_or_else(no_row)?;
                rows.push(Some((row.file, object.clone())));
            }
        }
        let base_from = self.base_from.lock();
        let state = InMemory {
            applied: &applied,
            base_from: &base_from,
            store: self,
        };
        NamedRows::of(rows, seen, shards, &state)
    }

    fn name_insert(
        &self,
        ns: NamespaceId,
        name: SealedName,
        id: CompositionId,
    ) -> Result<(), PersistentStoreError> {
        // Caller is responsible for pre-flight conditional checks
        // (If-None-Match etc.).
        //
        // **Cross-surface seq contract (ADR-047 MF-9):** this is the
        // sync-surface path — unconditional bind + clear the stored
        // perspective-seq stamp (so the next async write with
        // `Some(seq)` wins LWW; `None` is treated as `-∞` against
        // any incoming async seq).
        let mut names = self.names.lock();
        let file = own_file(id, names.files.contains_key(&id));
        names.bind(ns, name, id, file, None);
        Ok(())
    }

    fn name_seq_lookup(
        &self,
        ns: NamespaceId,
        name: &NameToken,
    ) -> Result<Option<PerspectiveSeq>, PersistentStoreError> {
        Ok(self.names.lock().seqs.get(&(ns, *name)).copied())
    }

    fn name_seq_record(
        &self,
        ns: NamespaceId,
        name: NameToken,
        seq: Option<PerspectiveSeq>,
    ) -> Result<(), PersistentStoreError> {
        let name_seqs = &mut self.names.lock().seqs;
        let key = (ns, name);
        match seq {
            Some(s) => {
                name_seqs.insert(key, s);
            }
            None => {
                name_seqs.remove(&key);
            }
        }
        Ok(())
    }

    fn name_remove(&self, ns: NamespaceId, name: &NameToken) -> Result<bool, PersistentStoreError> {
        Ok(self.names.lock().unbind(&(ns, *name)))
    }

    fn name_list(
        &self,
        ns: NamespaceId,
    ) -> Result<Vec<(SealedName, CompositionId, CompositionId)>, PersistentStoreError> {
        Ok(self
            .names
            .lock()
            .rows
            .iter()
            .filter(|((n, _), _)| *n == ns)
            .map(|(&(_, token), row)| {
                let sealed = row.sealed.clone();
                (SealedName { token, sealed }, row.id, row.file)
            })
            .collect())
    }

    fn last_applied_seq(&self, shard_id: ShardId) -> Result<SequenceNumber, PersistentStoreError> {
        Ok(self
            .last_applied_seq
            .lock()
            .get(&shard_id)
            .copied()
            .unwrap_or(SequenceNumber(0)))
    }

    fn stuck_state(
        &self,
        shard_id: ShardId,
    ) -> Result<Option<(SequenceNumber, u32)>, PersistentStoreError> {
        Ok(self
            .stuck_state
            .lock()
            .get(&shard_id)
            .copied()
            .unwrap_or(None))
    }

    fn halted(&self, shard_id: ShardId) -> Result<bool, PersistentStoreError> {
        Ok(self.halted.lock().get(&shard_id).copied().unwrap_or(false))
    }

    fn halted_any(&self) -> Result<bool, PersistentStoreError> {
        Ok(self.halted.lock().values().any(|&v| v))
    }

    fn apply_hydration_batch(&self, batch: HydrationBatch) -> Result<(), PersistentStoreError> {
        let mut compositions = self.compositions.lock();
        let mut names = self.names.lock();
        let mut owner = self.owner.lock();
        for comp in batch.puts {
            self.note(&comp);
            owner.insert(comp.id, batch.shard_id);
            compositions.insert(comp.id, comp);
        }
        for id in batch.owned {
            owner.insert(id, batch.shard_id);
        }
        for id in batch.removes {
            owner.remove(&id);
            compositions.remove(&id);
        }
        for op in batch.name_ops {
            match op {
                NameOp::Bind {
                    ns,
                    name,
                    id,
                    file,
                    seq,
                } => {
                    if !names.bind(ns, name, id, file, seq) {
                        tracing::debug!(comp_id = %id.0, incoming = ?seq, "name-bind: skipped");
                    }
                }
                NameOp::Unbind(id) => names.unbind_object(id),
            }
        }
        self.gone
            .lock()
            .entry(batch.shard_id)
            .or_default()
            .and(&batch.gone);
        self.as_files.lock().extend(batch.as_files);
        self.last_applied_seq
            .lock()
            .insert(batch.shard_id, batch.new_last_applied_seq);
        if let Some(stuck) = batch.stuck_state {
            self.stuck_state.lock().insert(batch.shard_id, stuck);
        }
        if let Some(halted) = batch.halted {
            self.halted.lock().insert(batch.shard_id, halted);
        }
        self.namespaces
            .lock()
            .extend(batch.namespaces.into_iter().map(|ns| (ns.id, ns)));
        Ok(())
    }

    fn namespaces(&self) -> Result<Vec<Namespace>, PersistentStoreError> {
        Ok(self.namespaces.lock().values().cloned().collect())
    }

    fn given(&self, shard_id: ShardId) -> Result<Vec<GivenPart>, PersistentStoreError> {
        let given = self.given.lock().get(&shard_id).cloned();
        Ok(given.unwrap_or_default())
    }

    fn owner_of(&self, id: CompositionId) -> Result<Option<ShardId>, PersistentStoreError> {
        Ok(self.owner.lock().get(&id).copied())
    }

    fn replaced(
        &self,
        after: Option<CompositionId>,
        at_most: usize,
    ) -> Result<Vec<CompositionId>, PersistentStoreError> {
        let rows = self.compositions.lock();
        let rows = rows.values().filter(|row| row.node.replaced_by.is_some());
        let aside = self.aside.lock();
        let rows = rows.filter(|row| !aside.contains(&row.id));
        let rows = rows.filter(|row| after.is_none_or(|after| row.id.0 > after.0));
        let mut ids: Vec<_> = rows.map(|row| row.id).collect();
        ids.sort_unstable_by_key(|id| id.0);
        ids.truncate(at_most);
        Ok(ids)
    }

    fn set_aside(&self, ids: &[CompositionId]) -> Result<(), PersistentStoreError> {
        self.aside.lock().extend(ids);
        Ok(())
    }

    fn aside(
        &self,
        until_ms: u64,
        after: Option<(u64, CompositionId)>,
        at_most: usize,
    ) -> Result<Vec<(u64, CompositionId)>, PersistentStoreError> {
        let (rows, aside) = (self.compositions.lock(), self.aside.lock());
        let rows = aside.iter().filter_map(|id| rows.get(id));
        let rows = rows.filter(|row| row.node.replaced_by.is_some());
        let mut all: Vec<_> = rows.map(|row| (row.node.ended_ms, row.id)).collect();
        all.retain(|(ms, id)| *ms <= until_ms && after.is_none_or(|a| (a.0, a.1 .0) < (*ms, id.0)));
        all.sort_unstable_by_key(|(ms, id)| (*ms, id.0));
        all.truncate(at_most);
        Ok(all)
    }

    fn not_aside(&self, _ended_ms: u64, id: CompositionId) -> Result<(), PersistentStoreError> {
        self.aside.lock().remove(&id);
        Ok(())
    }

    fn give_rows(&self, part: &GivenPart) -> Result<(), PersistentStoreError> {
        if !note_given(self.given.lock().entry(part.from).or_default(), *part) {
            return Ok(());
        }
        let mut compositions = self.compositions.lock();
        let names = self.names.lock();
        let mut owner = self.owner.lock();
        let goes = |s: &ShardId| part.at.is_some() && *s == part.from;
        for (id, shard) in owner.iter_mut().filter(|(_, s)| goes(s)) {
            let name = names.of.get(id).map(|key| key.1);
            let row = compositions.get_mut(id);
            let after = row.and_then(|r| part.after(r, name).map(|after| (r, after)));
            if let Some((row, (after, goes))) = after {
                *row = after;
                if goes {
                    *shard = part.to;
                }
            }
        }
        let mut gone = self.gone.lock();
        let of_old = gone.get(&part.from).cloned().unwrap_or_default();
        gone.entry(part.to).or_default().and(&of_old);
        let mut positions = self.last_applied_seq.lock();
        let from = positions.get(&part.from).copied();
        for (shard, to) in part.moves(from.unwrap_or(SequenceNumber(0))) {
            positions.insert(shard, to);
            self.stuck_state.lock().insert(shard, None);
            self.halted.lock().insert(shard, false);
        }
        Ok(())
    }

    fn export_shard_base(&self, shard_id: ShardId) -> Result<ShardBase, PersistentStoreError> {
        // Hold every lock the hydrator's apply takes, so the read is one
        // instant.
        let compositions = self.compositions.lock();
        let held = self.names.lock();
        let owner = self.owner.lock();
        let last_applied = self.last_applied_seq.lock().get(&shard_id).copied();
        let mut comps: Vec<Composition> = owner
            .iter()
            .filter(|(_, s)| **s == shard_id)
            .filter_map(|(id, _)| compositions.get(id).cloned())
            .collect();
        comps.sort_by_key(|c| c.id.0);
        let names: Vec<BaseName> = comps
            .iter()
            .filter_map(|c| {
                let key = *held.of.get(&c.id)?;
                let row = held.rows.get(&key)?;
                let (token, sealed) = (key.1, row.sealed.clone());
                let seq = held.seqs.get(&key).copied();
                Some((key.0, SealedName { token, sealed }, c.id, row.file, seq))
            })
            .collect();
        let checks = self.name_checks.lock();
        let spaces: std::collections::HashSet<NamespaceId> = names.iter().map(|n| n.0).collect();
        let name_checks = spaces
            .into_iter()
            .filter_map(|ns| Some((ns, *checks.get(&ns)?)))
            .collect();
        let recorded = self.namespaces.lock();
        let recorded = recorded.values().filter(|ns| ns.shard_id == shard_id);
        Ok(ShardBase {
            shard_id,
            last_applied: last_applied.unwrap_or(SequenceNumber(0)),
            compositions: comps,
            names,
            name_checks,
            namespaces: recorded.cloned().collect(),
            given: self
                .given
                .lock()
                .get(&shard_id)
                .cloned()
                .unwrap_or_default(),
            gone: self.gone.lock().get(&shard_id).cloned().unwrap_or_default(),
        })
    }

    fn base_from(&self, shard_id: ShardId) -> Result<SequenceNumber, PersistentStoreError> {
        let from = self.base_from.lock().get(&shard_id).copied();
        Ok(from.unwrap_or(SequenceNumber(0)))
    }

    fn need_base(
        &self,
        shard_id: ShardId,
        from: SequenceNumber,
    ) -> Result<(), PersistentStoreError> {
        let mut base_from = self.base_from.lock();
        let known = base_from.entry(shard_id).or_insert(from);
        *known = from.max(*known);
        Ok(())
    }

    fn drop_closed(&self, shard_id: ShardId) -> Result<(), PersistentStoreError> {
        let mut compositions = self.compositions.lock();
        let mut names = self.names.lock();
        let mut owner = self.owner.lock();
        let given = self.given.lock();
        if given.get(&shard_id).is_some_and(|g| gave_all(g)) {
            return Ok(());
        }
        let rows = owner.iter().filter(|(_, s)| **s == shard_id);
        let rows: Vec<CompositionId> = rows.map(|(id, _)| *id).collect();
        for id in rows {
            owner.remove(&id);
            compositions.remove(&id);
            names.unbind_object(id);
        }
        self.last_applied_seq.lock().remove(&shard_id);
        self.stuck_state.lock().insert(shard_id, None);
        self.halted.lock().insert(shard_id, false);
        Ok(())
    }

    fn install_shard_base(
        &self,
        mut base: ShardBase,
        born: &[Born],
    ) -> Result<(), PersistentStoreError> {
        let mut compositions = self.compositions.lock();
        let mut names = self.names.lock();
        let mut owner = self.owner.lock();
        let mut checks = self.name_checks.lock();
        for (ns, check) in &base.name_checks {
            if checks.get(ns).is_some_and(|c| c != check) {
                return Err(PersistentStoreError::NameKeyMismatch(*ns));
            }
        }
        checks.extend(base.name_checks);
        let shard = base.shard_id;
        let mut given = self.given.lock();
        let here = given.get(&shard).cloned().unwrap_or_default();
        if given_with(&here, &mut base.given) {
            base.compositions.clear();
        }
        let line = line_up_to(base.last_applied, born);
        let merged = line.clone().filter(|b| b.whole);
        let shard_rows: Vec<CompositionId> = owner
            .iter()
            .filter(|(_, s)| **s == shard || merged.clone().any(|b| b.of == **s))
            .map(|(id, _)| *id)
            .collect();
        for id in shard_rows {
            owner.remove(&id);
            compositions.remove(&id);
            names.unbind_object(id);
        }
        let mut installed = std::collections::HashSet::new();
        for comp in base.compositions {
            if owner.get(&comp.id).is_some_and(|s| *s != shard) {
                continue;
            }
            self.note(&comp);
            owner.insert(comp.id, shard);
            installed.insert(comp.id);
            compositions.insert(comp.id, comp);
        }
        for (ns, name, id, file, seq) in base.names {
            if installed.contains(&id) {
                if renamed(&compositions[&id], &name.token) {
                    self.as_files.lock().insert(ns);
                }
                names.place(ns, name, id, file, seq);
            }
        }
        self.namespaces
            .lock()
            .extend(base.namespaces.into_iter().map(|ns| (ns.id, ns)));
        self.last_applied_seq
            .lock()
            .insert(shard, base.last_applied);
        self.stuck_state.lock().insert(shard, None);
        self.halted.lock().insert(shard, false);
        given.insert(shard, base.given);
        self.gone.lock().entry(shard).or_default().and(&base.gone);
        for b in merged {
            let part = GivenPart::whole(b.of, shard, b.cut, Some(b.at));
            note_given(given.entry(b.of).or_default(), part);
        }
        let mut base_from = self.base_from.lock();
        for split in line {
            let from = base_from.entry(split.of).or_insert(split.cut);
            *from = split.cut.max(*from);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// ADR-047 MF-1 / MF-9 — per-name perspective-seq LWW guard tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod lww_guard_tests {
    use super::*;
    use crate::naming::testing::{sealed, token};
    use kiseki_common::ids::NodeId;
    use kiseki_common::time::HybridLogicalClock;

    fn ns() -> NamespaceId {
        NamespaceId(uuid::Uuid::from_u128(2))
    }
    fn id(n: u128) -> CompositionId {
        CompositionId(uuid::Uuid::from_u128(n))
    }
    fn seq(physical_ms: u64, logical: u32, node: u64) -> PerspectiveSeq {
        PerspectiveSeq(HybridLogicalClock {
            physical_ms,
            logical,
            node_id: NodeId(node),
        })
    }

    // --- Pure predicate tests (lww_accepts_bind) --------------------------

    #[test]
    fn lww_predicate_table() {
        // sync incoming always wins
        assert!(lww_accepts_bind(None, None));
        assert!(lww_accepts_bind(Some(seq(1, 0, 1)), None));
        // None stored, Some incoming → accept (None < Some(_))
        assert!(lww_accepts_bind(None, Some(seq(1, 0, 1))));
        // Equal seqs → idempotent accept
        assert!(lww_accepts_bind(Some(seq(5, 0, 1)), Some(seq(5, 0, 1))));
        // Newer incoming → accept
        assert!(lww_accepts_bind(Some(seq(5, 0, 1)), Some(seq(6, 0, 1))));
        // Older incoming → reject
        assert!(!lww_accepts_bind(Some(seq(6, 0, 1)), Some(seq(5, 0, 1))));
        // Same physical_ms, newer logical → accept
        assert!(lww_accepts_bind(Some(seq(5, 0, 1)), Some(seq(5, 1, 1))));
        // Same physical_ms, older logical → reject
        assert!(!lww_accepts_bind(Some(seq(5, 1, 1)), Some(seq(5, 0, 1))));
    }

    // --- MemoryStorage bind/unbind paths ----------------------------------

    #[test]
    fn bind_guard_async_newer_wins() {
        let store = MemoryStorage::new();
        let ns = ns();
        // First: bind name with seq=2
        assert!(store
            .name_insert_with_seq(ns, sealed(ns, "k"), id(1), Some(seq(2, 0, 1)))
            .unwrap());
        assert_eq!(store.name_lookup(ns, &token(ns, "k")).unwrap(), Some(id(1)));
        // Then: bind same name with seq=3, different id → wins
        assert!(store
            .name_insert_with_seq(ns, sealed(ns, "k"), id(2), Some(seq(3, 0, 1)))
            .unwrap());
        assert_eq!(store.name_lookup(ns, &token(ns, "k")).unwrap(), Some(id(2)));
        assert_eq!(
            store.name_seq_lookup(ns, &token(ns, "k")).unwrap(),
            Some(seq(3, 0, 1))
        );
    }

    #[test]
    fn bind_guard_async_older_skipped() {
        let store = MemoryStorage::new();
        let ns = ns();
        // First: bind with seq=3
        assert!(store
            .name_insert_with_seq(ns, sealed(ns, "k"), id(1), Some(seq(3, 0, 1)))
            .unwrap());
        // Then: try to bind with seq=2 → REJECTED
        assert!(!store
            .name_insert_with_seq(ns, sealed(ns, "k"), id(2), Some(seq(2, 0, 1)))
            .unwrap());
        // Lookup still resolves to original id; stored seq unchanged
        assert_eq!(store.name_lookup(ns, &token(ns, "k")).unwrap(), Some(id(1)));
        assert_eq!(
            store.name_seq_lookup(ns, &token(ns, "k")).unwrap(),
            Some(seq(3, 0, 1))
        );
    }

    #[test]
    fn bind_guard_equal_seq_idempotent() {
        let store = MemoryStorage::new();
        let ns = ns();
        assert!(store
            .name_insert_with_seq(ns, sealed(ns, "k"), id(1), Some(seq(3, 0, 1)))
            .unwrap());
        // Same seq, same id → idempotent accept (a retry of the same write).
        assert!(store
            .name_insert_with_seq(ns, sealed(ns, "k"), id(1), Some(seq(3, 0, 1)))
            .unwrap());
        assert_eq!(store.name_lookup(ns, &token(ns, "k")).unwrap(), Some(id(1)));
        assert_eq!(
            store.name_seq_lookup(ns, &token(ns, "k")).unwrap(),
            Some(seq(3, 0, 1))
        );
    }

    #[test]
    fn bind_guard_sync_always_binds() {
        let store = MemoryStorage::new();
        let ns = ns();
        // sync writes through name_insert (the plain sync entry point).
        store.name_insert(ns, sealed(ns, "k"), id(1)).unwrap();
        store.name_insert(ns, sealed(ns, "k"), id(2)).unwrap();
        // Second sync write wins — raft commit order is authoritative.
        assert_eq!(store.name_lookup(ns, &token(ns, "k")).unwrap(), Some(id(2)));
        // Sync clears the seq stamp.
        assert_eq!(store.name_seq_lookup(ns, &token(ns, "k")).unwrap(), None);
    }

    #[test]
    fn bind_guard_sync_then_async_async_wins() {
        let store = MemoryStorage::new();
        let ns = ns();
        // Sync first: no seq stamped.
        store.name_insert(ns, sealed(ns, "k"), id(1)).unwrap();
        assert_eq!(store.name_seq_lookup(ns, &token(ns, "k")).unwrap(), None);
        // Async with Some(seq) → None < Some(_), so async wins.
        assert!(store
            .name_insert_with_seq(ns, sealed(ns, "k"), id(2), Some(seq(5, 0, 1)))
            .unwrap());
        assert_eq!(store.name_lookup(ns, &token(ns, "k")).unwrap(), Some(id(2)));
        assert_eq!(
            store.name_seq_lookup(ns, &token(ns, "k")).unwrap(),
            Some(seq(5, 0, 1))
        );
    }

    #[test]
    fn bind_guard_async_then_sync_sync_wins() {
        let store = MemoryStorage::new();
        let ns = ns();
        // Async first: stamp seq=5.
        assert!(store
            .name_insert_with_seq(ns, sealed(ns, "k"), id(1), Some(seq(5, 0, 1)))
            .unwrap());
        assert_eq!(
            store.name_seq_lookup(ns, &token(ns, "k")).unwrap(),
            Some(seq(5, 0, 1))
        );
        // Sync (None) → unconditional bind. Sync wins, stamp cleared.
        store.name_insert(ns, sealed(ns, "k"), id(2)).unwrap();
        assert_eq!(store.name_lookup(ns, &token(ns, "k")).unwrap(), Some(id(2)));
        assert_eq!(store.name_seq_lookup(ns, &token(ns, "k")).unwrap(), None);
    }

    #[test]
    fn hydration_batch_lww_guard_drops_older_insert() {
        // A hydration apply with an older-seq Create must not regress
        // the newer-seq binding.
        let store = MemoryStorage::new();
        let ns = ns();
        assert!(store
            .name_insert_with_seq(ns, sealed(ns, "k"), id(1), Some(seq(5, 0, 1)))
            .unwrap());
        let batch = HydrationBatch {
            shard_id: ShardId(uuid::Uuid::from_u128(1)),
            puts: Vec::new(),
            removes: Vec::new(),
            owned: Vec::new(),
            name_ops: vec![NameOp::Bind {
                file: id(2),
                ns,
                name: sealed(ns, "k"),
                id: id(2),
                seq: Some(seq(2, 0, 1)),
            }],
            namespaces: Vec::new(),
            new_last_applied_seq: SequenceNumber(0),
            stuck_state: None,
            halted: None,
            migrated_chunk_evictions: Vec::new(),
            gone: crate::rights::JudgedBy::default(),
            as_files: Vec::new(),
        };
        store.apply_hydration_batch(batch).unwrap();
        assert_eq!(store.name_lookup(ns, &token(ns, "k")).unwrap(), Some(id(1)));
        assert_eq!(
            store.name_seq_lookup(ns, &token(ns, "k")).unwrap(),
            Some(seq(5, 0, 1))
        );
    }
}
