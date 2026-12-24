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

use kiseki_common::ids::{CompositionId, NamespaceId, SequenceNumber, ShardId};
use kiseki_log::intent::PerspectiveSeq;

use super::error::PersistentStoreError;
use crate::composition::Composition;
use crate::namespace::Namespace;
use crate::naming::{NameToken, SealedName};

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
    /// previously bound to a name); the backend is allowed to skip
    /// the reverse-name pre-flight read on that basis. The forward
    /// `(ns, name)` cascade-replace check still runs because the
    /// caller may not have pre-validated the binding (S3 PUT-
    /// overwrite without `If-None-Match`).
    ///
    /// Atomic create-then-name. Stores `comp` AND binds `(ns, name)`
    /// → `comp.id` in a single backend batch — one journal-mutex
    /// acquisition + one fsync instead of two. The persistent
    /// backend MUST commit both atomically (no observable state
    /// where the composition exists but the name is missing, or
    /// vice versa).
    ///
    /// `prior_id` is the existing `(ns, name) → comp_id` binding
    /// observed by the caller under the storage lock (or `None`
    /// when no binding exists). The backend uses this to drive the
    /// overwrite-replace cascade (drop the stale reverse for the
    /// old `comp_id`) without paying its own pre-flight read.
    /// Callers that don't already hold the lookup result pass
    /// whatever they have; the persistent backend may do its own
    /// lookup if `prior_id` is unreliable, but the
    /// gateway-driven path always supplies it from the same
    /// storage-critical-section that drives this call.
    ///
    /// Caller MUST guarantee `comp.id` is freshly minted (never
    /// previously bound to a name). The forward `(ns, name)`
    /// cascade-replace check uses `prior_id`; the reverse-name
    /// pre-flight on `comp.id` is skipped on that basis.
    ///
    /// Default implementation: sequential `put` + `name_insert`,
    /// ignoring `prior_id` (in-memory backends do their cascade
    /// inside `name_insert` anyway, where the lookup is O(1) and
    /// not worth bypassing). Persistent backends override to fold
    /// both into one batch and consume `prior_id`.
    fn put_with_name(
        &self,
        comp: Composition,
        ns: NamespaceId,
        name: SealedName,
        _prior_id: Option<CompositionId>,
    ) -> Result<(), PersistentStoreError> {
        let id = comp.id;
        self.put(comp)?;
        self.name_insert(ns, name, id)
    }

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

    /// Every `(name, composition_id)` binding in a namespace, in no useful
    /// order: the store cannot read the names, so whoever opens them sorts
    /// and filters.
    fn name_list(
        &self,
        ns: NamespaceId,
    ) -> Result<Vec<(SealedName, CompositionId)>, PersistentStoreError>;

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
    fn install_shard_base(&self, base: ShardBase) -> Result<(), PersistentStoreError>;

    /// Whether `ns` may have directories. An object PUT asks this before it
    /// looks its name up, which it does not pay for where only S3 writes.
    fn may_have_directories(&self, ns: NamespaceId) -> Result<bool, PersistentStoreError>;
}

/// One name binding carried by a [`ShardBase`]:
/// `(namespace, name, composition, perspective seq stamp)`.
pub type BaseName = (
    NamespaceId,
    SealedName,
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
    Bind {
        /// Namespace of the name.
        ns: NamespaceId,
        /// The name.
        name: SealedName,
        /// The composition it resolves to.
        id: CompositionId,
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

type NameRowKey = (NamespaceId, NameToken);

/// In-memory `CompositionStorage` for tests and single-node clusters.
///
/// All fields use interior mutability so the `CompositionStorage`
/// trait can take `&self` on writes (the persistent fjall backend
/// natively supports `&self` thanks to fjall's internal journal
/// mutex; the in-memory backend mirrors that contract via
/// `parking_lot::Mutex` here).
pub struct MemoryStorage {
    compositions: parking_lot::Mutex<HashMap<CompositionId, Composition>>,
    /// Name index forward: (`namespace_id`, token) → `composition_id` and
    /// the sealed name.
    /// Maintained alongside the composition table; persisted as part
    /// of `apply_hydration_batch` on the leader and updated atomically
    /// with the underlying composition mutations on followers via
    /// `name_ops`.
    names: parking_lot::Mutex<HashMap<NameRowKey, (CompositionId, Vec<u8>)>>,
    /// Set with the first directory, in any namespace.
    directories: std::sync::atomic::AtomicBool,
    /// Name index reverse: `composition_id` → (`namespace_id`, name). Used
    /// by Delete deltas to find what to unbind. A composition without
    /// a name (NFS path, internal use) has no entry here.
    names_reverse: parking_lot::Mutex<HashMap<CompositionId, NameRowKey>>,
    /// ADR-047 MF-1: per-name perspective-seq stamp for the LWW
    /// guard. `Some(_)` = the binding was last touched by an async
    /// (decoupled-ack) write at that seq; absent = the binding was
    /// sync-bound (or the stamp was cleared by a sync overwrite).
    /// Lives in its own map so a sync write that goes through
    /// `name_insert` keeps the existing fast path (clears the seq
    /// via `name_seq_record(None)`).
    name_seqs: parking_lot::Mutex<HashMap<NameRowKey, PerspectiveSeq>>,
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
    /// ADR-040 §D6.2: the log shard whose hydrator last wrote each row.
    owner: parking_lot::Mutex<HashMap<CompositionId, ShardId>>,
    /// ADR-040 §D11: namespaces recorded from the log.
    namespaces: parking_lot::Mutex<HashMap<NamespaceId, Namespace>>,
}

impl std::fmt::Debug for MemoryStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryStorage")
            .field("compositions_len", &self.compositions.lock().len())
            .field("names_len", &self.names.lock().len())
            .finish_non_exhaustive()
    }
}

impl MemoryStorage {
    /// Construct an empty in-memory storage.
    #[must_use]
    pub fn new() -> Self {
        Self {
            compositions: parking_lot::Mutex::new(HashMap::new()),
            names: parking_lot::Mutex::new(HashMap::new()),
            directories: std::sync::atomic::AtomicBool::new(false),
            names_reverse: parking_lot::Mutex::new(HashMap::new()),
            name_seqs: parking_lot::Mutex::new(HashMap::new()),
            name_checks: parking_lot::Mutex::new(HashMap::new()),
            last_applied_seq: parking_lot::Mutex::new(HashMap::new()),
            stuck_state: parking_lot::Mutex::new(HashMap::new()),
            halted: parking_lot::Mutex::new(HashMap::new()),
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
    }
}

impl CompositionStorage for MemoryStorage {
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

    fn put(&self, comp: Composition) -> Result<(), PersistentStoreError> {
        self.note(&comp);
        self.compositions.lock().insert(comp.id, comp);
        Ok(())
    }

    fn remove(&self, id: CompositionId) -> Result<bool, PersistentStoreError> {
        // Drop the name binding when the composition goes away —
        // otherwise a future PUT to the same key would resolve to a
        // dangling composition_id. The reverse map AND the per-name
        // seq stamp stay consistent.
        let key = self.names_reverse.lock().remove(&id);
        if let Some(key) = key {
            self.names.lock().remove(&key);
            self.name_seqs.lock().remove(&key);
        }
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
        Ok(self.names.lock().get(&(ns, *name)).map(|(id, _)| *id))
    }

    fn name_for(
        &self,
        id: CompositionId,
    ) -> Result<Option<(NamespaceId, SealedName)>, PersistentStoreError> {
        // Forward before reverse, as every writer locks them.
        let names = self.names.lock();
        let Some(&(ns, token)) = self.names_reverse.lock().get(&id) else {
            return Ok(None);
        };
        Ok(names.get(&(ns, token)).map(|(_, sealed)| {
            let sealed = sealed.clone();
            (ns, SealedName { token, sealed })
        }))
    }

    fn name_insert(
        &self,
        ns: NamespaceId,
        name: SealedName,
        id: CompositionId,
    ) -> Result<(), PersistentStoreError> {
        // Overwrite-replace: if name already binds to a different
        // composition, drop the old reverse entry. If id already has a
        // name, drop its old forward entry. Caller is responsible for
        // pre-flight conditional checks (If-None-Match etc.).
        //
        // **Cross-surface seq contract (ADR-047 MF-9):** this is the
        // sync-surface path — unconditional bind + clear the stored
        // perspective-seq stamp (so the next async write with
        // `Some(seq)` wins LWW; `None` is treated as `-∞` against
        // any incoming async seq).
        let mut names = self.names.lock();
        let mut names_reverse = self.names_reverse.lock();
        let mut name_seqs = self.name_seqs.lock();
        let key = (ns, name.token);
        if let Some((old_id, _)) = names.insert(key, (id, name.sealed)) {
            if old_id != id {
                names_reverse.remove(&old_id);
            }
        }
        if let Some(old_key) = names_reverse.insert(id, key) {
            if old_key != key {
                names.remove(&old_key);
                name_seqs.remove(&old_key);
            }
        }
        // Sync write: clear the seq stamp.
        name_seqs.remove(&key);
        Ok(())
    }

    fn name_seq_lookup(
        &self,
        ns: NamespaceId,
        name: &NameToken,
    ) -> Result<Option<PerspectiveSeq>, PersistentStoreError> {
        Ok(self.name_seqs.lock().get(&(ns, *name)).copied())
    }

    fn name_seq_record(
        &self,
        ns: NamespaceId,
        name: NameToken,
        seq: Option<PerspectiveSeq>,
    ) -> Result<(), PersistentStoreError> {
        let mut name_seqs = self.name_seqs.lock();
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
        let key = (ns, *name);
        let mut names = self.names.lock();
        let mut names_reverse = self.names_reverse.lock();
        let mut name_seqs = self.name_seqs.lock();
        // Sync unbind: clear the seq stamp unconditionally.
        name_seqs.remove(&key);
        if let Some((id, _)) = names.remove(&key) {
            names_reverse.remove(&id);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn name_list(
        &self,
        ns: NamespaceId,
    ) -> Result<Vec<(SealedName, CompositionId)>, PersistentStoreError> {
        Ok(self
            .names
            .lock()
            .iter()
            .filter(|((n, _), _)| *n == ns)
            .map(|(&(_, token), (id, sealed))| {
                let sealed = sealed.clone();
                (SealedName { token, sealed }, *id)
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
        let mut names_reverse = self.names_reverse.lock();
        let mut name_seqs = self.name_seqs.lock();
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
        // ADR-047 MF-1 / MF-9 — per-name LWW guard. For each insert,
        // bind iff `lww_accepts_bind(stored_seq, incoming_seq)`. The
        // sync-surface case (`incoming = None`) binds unconditionally
        // AND clears the stored seq (`-∞` stamp); async (`Some(seq)`)
        // updates the stamp on accept.
        for op in batch.name_ops {
            let (ns, name, id, incoming_seq) = match op {
                NameOp::Bind { ns, name, id, seq } => (ns, name, id, seq),
                NameOp::Unbind(id) => {
                    if let Some(key) = names_reverse.remove(&id) {
                        names.remove(&key);
                        name_seqs.remove(&key);
                    }
                    continue;
                }
            };
            let key = (ns, name.token);
            let stored = name_seqs.get(&key).copied();
            if !lww_accepts_bind(stored, incoming_seq) {
                tracing::debug!(
                    ns = %ns.0,
                    comp_id = %id.0,
                    stored = ?stored,
                    incoming = ?incoming_seq,
                    "name-bind: skipped (LWW guard: incoming seq < stored)",
                );
                continue;
            }
            // Overwrite-replace cascade (matches `name_insert`).
            if let Some((old_id, _)) = names.insert(key, (id, name.sealed)) {
                if old_id != id {
                    names_reverse.remove(&old_id);
                }
            }
            if let Some(old_key) = names_reverse.insert(id, key) {
                if old_key != key {
                    names.remove(&old_key);
                    name_seqs.remove(&old_key);
                }
            }
            match incoming_seq {
                Some(s) => {
                    name_seqs.insert(key, s);
                }
                None => {
                    name_seqs.remove(&key);
                }
            }
        }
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

    fn export_shard_base(&self, shard_id: ShardId) -> Result<ShardBase, PersistentStoreError> {
        // Hold every lock the hydrator's apply takes, so the read is one
        // instant.
        let compositions = self.compositions.lock();
        let names_forward = self.names.lock();
        let names_reverse = self.names_reverse.lock();
        let name_seqs = self.name_seqs.lock();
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
                let key = *names_reverse.get(&c.id)?;
                let sealed = names_forward.get(&key)?.1.clone();
                let token = key.1;
                let seq = name_seqs.get(&key).copied();
                Some((key.0, SealedName { token, sealed }, c.id, seq))
            })
            .collect();
        let checks = self.name_checks.lock();
        let spaces: std::collections::HashSet<NamespaceId> = names.iter().map(|n| n.0).collect();
        let name_checks = spaces
            .into_iter()
            .filter_map(|ns| Some((ns, *checks.get(&ns)?)))
            .collect();
        Ok(ShardBase {
            shard_id,
            last_applied: last_applied.unwrap_or(SequenceNumber(0)),
            compositions: comps,
            names,
            name_checks,
        })
    }

    fn install_shard_base(&self, base: ShardBase) -> Result<(), PersistentStoreError> {
        let mut compositions = self.compositions.lock();
        let mut names = self.names.lock();
        let mut names_reverse = self.names_reverse.lock();
        let mut name_seqs = self.name_seqs.lock();
        let mut owner = self.owner.lock();
        let mut checks = self.name_checks.lock();
        for (ns, check) in &base.name_checks {
            if checks.get(ns).is_some_and(|c| c != check) {
                return Err(PersistentStoreError::NameKeyMismatch(*ns));
            }
        }
        checks.extend(base.name_checks);
        let shard = base.shard_id;
        let shard_rows: Vec<CompositionId> = owner
            .iter()
            .filter(|(_, s)| **s == shard)
            .map(|(id, _)| *id)
            .collect();
        for id in shard_rows {
            owner.remove(&id);
            compositions.remove(&id);
            if let Some(key) = names_reverse.remove(&id) {
                names.remove(&key);
                name_seqs.remove(&key);
            }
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
        for (ns, name, id, seq) in base.names {
            if !installed.contains(&id) {
                continue;
            }
            let key = (ns, name.token);
            if let Some((prev, _)) = names.insert(key, (id, name.sealed)) {
                if prev != id {
                    names_reverse.remove(&prev);
                }
            }
            names_reverse.insert(id, key);
            match seq {
                Some(s) => name_seqs.insert(key, s),
                None => name_seqs.remove(&key),
            };
        }
        self.last_applied_seq
            .lock()
            .insert(shard, base.last_applied);
        self.stuck_state.lock().insert(shard, None);
        self.halted.lock().insert(shard, false);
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
        };
        store.apply_hydration_batch(batch).unwrap();
        assert_eq!(store.name_lookup(ns, &token(ns, "k")).unwrap(), Some(id(1)));
        assert_eq!(
            store.name_seq_lookup(ns, &token(ns, "k")).unwrap(),
            Some(seq(5, 0, 1))
        );
    }
}
