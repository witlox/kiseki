//! Composition hydrator (Phase 16f → ADR-040 rev 2).
//!
//! Followers reconstruct their `CompositionStore` from the Raft-
//! replicated delta log. The hydrator polls the log for new `Create`,
//! `Update`, and `Delete` deltas, decodes the payload, and applies
//! the resulting state changes through `CompositionStorage::apply_hydration_batch`
//! (a single atomic backend batch per poll — atomic under crash, I-CP1).
//!
//! Per ADR-040 §D5.1 + I-CP6, each delta has one of three outcomes:
//!
//!   - **Applied**: the data change committed (or was a no-op such as
//!     `Finalize`); advance `last_applied_seq`.
//!   - **Permanent skip**: the delta is structurally un-applyable (bad
//!     payload length, decode error, unknown discriminator); advance,
//!     warn, increment `kiseki_composition_hydrator_skip_total{reason}`.
//!   - **Transient skip**: an upstream condition (namespace not yet
//!     replicated, prior Create not yet applied for an Update) is
//!     expected to clear; do **not** advance, retry on the next poll.
//!     After `KISEKI_HYDRATOR_TRANSIENT_RETRIES` consecutive transient
//!     skips on the same delta (default 100, ≈10 s at 100 ms cadence),
//!     emit `kiseki_composition_hydrator_stalled = 1` and keep retrying;
//!     never advance (I-CP6 as amended 2026-12-15, G35c). The alarm
//!     clears when the delta applies.
//!
//! The retry counter is durable — persisted alongside `last_applied_seq`
//! in the same backend batch (I-1 / N-1 closure) — so a crash-loop
//! accumulates retries reliably and the alarm fires after the threshold
//! regardless of process restarts.
//!
//! ADR-040 §D6.3 self-defense: if the response from `read_deltas` shows
//! a sequence gap (the first delta's sequence > `last_applied + 1`, or
//! the response is empty but `shard_health.tip > last_applied`), the
//! log has been compacted past us. The hydrator enters halt mode:
//! emits one throttled `tracing::error!`, sets
//! `kiseki_composition_hydrator_stalled = 1`, stops polling. Existing
//! reads still serve from the persistent store. Recovery is operator-
//! driven (wipe the metadata directory + restart).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use kiseki_common::ids::{CompositionId, SequenceNumber, ShardId};
use kiseki_common::shard_range::key_in_shard_range_bytes32;
use kiseki_log::delta::{Delta, OperationType};
use kiseki_log::shard_kernel::hydrator_admits;
use kiseki_log::splitting::{Born, CutNote, JoinNote};
use kiseki_log::traits::{LogOps, ReadDeltasRequest};

use crate::composition::{
    decode_composition_delete_payload, decode_composition_update_payload, decode_create,
    Composition, CompositionStore, COMPOSITION_DELETE_PAYLOAD_LEN, INLINE_DATA_THRESHOLD,
};
use crate::hydration_signal::{Judged, Outcome, Removed};
use crate::metrics::{skip_reason, CompositionMetrics};
use crate::naming::{NameKeySource, NameToken, SealedName};
use crate::node::{NameCondition, NamedChange, Node};
use crate::persistent::storage::lww_accepts_bind;
use crate::persistent::{GivenPart, HydrationBatch, NameOp, PersistentStoreError};
use crate::rights::{JudgedBy, RightsNote, SealedRights};
use crate::sealing::{DeltaCodecError, DeltaPayloadCodec};
use kiseki_common::ids::NamespaceId;
use kiseki_log::intent::PerspectiveSeq;

/// In-progress staging state for a single poll's batch. Lets staging
/// functions see the effects of earlier deltas in the same batch
/// (e.g. Update of a comp that was Created earlier in the same poll
/// — the Update needs to see the staged Create, not the empty store).
struct Staging {
    shard: ShardId,
    /// `comp_id` → composition value, keyed for in-batch lookup.
    /// `puts` and `removes` are mutually exclusive: a remove
    /// supersedes any earlier put in the same batch.
    puts: HashMap<CompositionId, Composition>,
    /// Composition ids scheduled for delete in this batch.
    removes: HashSet<CompositionId>,
    /// Rows already present when their Create delta arrived, because this
    /// node wrote them itself (an NFS create, a multipart complete). The row
    /// needs no write, but it now belongs to this shard (ADR-040 §D6.2).
    owned: HashSet<CompositionId>,
    /// Changes to the name index, in delta order.
    name_ops: Vec<NameOp>,
    /// The name index with `name_ops` applied, as far as somebody asked.
    names: NamesNow,
    /// ADR-040 Phase 18 — namespaces to register in the in-memory
    /// `CompositionStore` wrapper before applying any Create deltas
    /// that reference them. Populated from
    /// `OperationType::NamespaceCreate` deltas. Applied via
    /// `CompositionStore::add_namespace` directly (not via the
    /// storage trait) since the namespace map lives outside the
    /// per-composition durable layer.
    namespace_inserts: Vec<crate::namespace::Namespace>,
    /// ADR-048 — chunk IDs whose hot-tier copy can be released after
    /// this batch commits. Populated by `stage_migrate_chunk_locations`
    /// when it flips a composition's `chunk_locations[i]` from `Hot`
    /// to `Cold`. The eviction hook reads this on commit + decrements
    /// the local chunk-store refcount on each id (I-SE4).
    migrated_chunk_evictions: Vec<kiseki_common::ids::ChunkId>,
    /// What became of each delete, and of each change with a condition.
    outcomes: Vec<(Judged, Outcome)>,
    /// The references that go with the rows those removed.
    removed: Vec<(Judged, Removed)>,
    /// See `HydrationBatch::gone`.
    gone: JudgedBy,
    /// See `HydrationBatch::as_files`.
    as_files: HashSet<NamespaceId>,
    /// The version that the Create in hand goes on from, if it is empty: its row goes once
    /// the new one has the name.
    emptied: Option<CompositionId>,
}

type NameKeyOf = (NamespaceId, NameToken);

/// The rows of the name index that a batch touches, with its first `done`
/// changes applied by the rules of `CompositionStorage::apply_hydration_batch`.
/// Only a delta that gives a name, or whose outcome depends on one, pays for it.
#[derive(Default)]
struct NamesNow {
    done: usize,
    /// What has a name: its object and its file. And the sequence it was bound
    /// with.
    at: HashMap<NameKeyOf, NameState>,
    /// The name an object has.
    of: HashMap<CompositionId, Option<NameKeyOf>>,
    /// The name a file has.
    files: HashMap<CompositionId, Option<(NamespaceId, SealedName)>>,
}

type NameState = (
    Option<(CompositionId, CompositionId)>,
    Option<PerspectiveSeq>,
);

impl NamesNow {
    fn at(
        &mut self,
        store: &CompositionStore,
        key: NameKeyOf,
    ) -> Result<NameState, PersistentStoreError> {
        if let Some(now) = self.at.get(&key) {
            return Ok(*now);
        }
        let (ns, token) = &key;
        let now = store.with_storage_locked(|s| {
            Ok::<_, PersistentStoreError>((
                s.file_named(*ns, token)?,
                s.name_seq_lookup(*ns, token)?,
            ))
        })?;
        self.at.insert(key, now);
        Ok(now)
    }

    fn of(
        &mut self,
        store: &CompositionStore,
        id: CompositionId,
    ) -> Result<Option<NameKeyOf>, PersistentStoreError> {
        if let Some(now) = self.of.get(&id) {
            return Ok(*now);
        }
        let now = store.with_storage_locked(|s| s.name_for(id))?;
        let now = now.map(|(ns, name)| (ns, name.token));
        self.of.insert(id, now);
        Ok(now)
    }

    /// The name that `file` has, and the object that is its version now.
    fn file(
        &mut self,
        store: &CompositionStore,
        file: CompositionId,
    ) -> Result<Option<(NamespaceId, SealedName, CompositionId)>, PersistentStoreError> {
        let named = if let Some(now) = self.files.get(&file) {
            now.clone()
        } else {
            let now = store.with_storage_locked(|s| s.file_lookup(file))?;
            let now = now.map(|f| (f.ns, f.name));
            self.files.insert(file, now.clone());
            now
        };
        let Some((ns, name)) = named else {
            return Ok(None);
        };
        let there = self.at(store, (ns, name.token))?.0;
        let there = there.filter(|(_, has)| *has == file);
        Ok(there.map(|(object, _)| (ns, name, object)))
    }

    fn catch_up(
        &mut self,
        store: &CompositionStore,
        ops: &[NameOp],
    ) -> Result<(), PersistentStoreError> {
        for op in &ops[self.done..] {
            // Everything is read before anything changes, so that a failed
            // read leaves no half of a change behind.
            match op {
                NameOp::Unbind(id) => {
                    if let Some(key) = self.of(store, *id)? {
                        if let Some((_, file)) = self.at(store, key)?.0 {
                            self.files.insert(file, None);
                        }
                        self.at.insert(key, (None, None));
                    }
                    self.of.insert(*id, None);
                }
                NameOp::Bind {
                    ns,
                    name,
                    id,
                    file,
                    seq,
                } => {
                    let key = (*ns, name.token);
                    let (there, stored) = self.at(store, key)?;
                    let before = self.of(store, *id)?.filter(|before| *before != key);
                    let moved = match before {
                        Some(before) => self.at(store, before)?.0,
                        None => None,
                    };
                    if lww_accepts_bind(stored, *seq) {
                        let file = crate::persistent::file_taken(
                            *file,
                            moved.map(|(_, file)| file),
                            there.map(|(_, file)| file),
                        );
                        if let Some((object, ended)) = there {
                            self.of.insert(object, None);
                            self.files.insert(ended, None);
                        }
                        // An object has one name: this one moves away.
                        if let Some(before) = before {
                            self.at.insert(before, (None, None));
                        }
                        self.at.insert(key, (Some((*id, file)), *seq));
                        self.of.insert(*id, Some(key));
                        self.files.insert(file, Some((*ns, name.clone())));
                    }
                }
            }
            self.done += 1;
        }
        Ok(())
    }
}

impl Staging {
    fn new(shard: ShardId) -> Self {
        Self {
            shard,
            puts: HashMap::new(),
            removes: HashSet::new(),
            owned: HashSet::new(),
            name_ops: Vec::new(),
            names: NamesNow::default(),
            namespace_inserts: Vec::new(),
            migrated_chunk_evictions: Vec::new(),
            as_files: HashSet::new(),
            outcomes: Vec::new(),
            removed: Vec::new(),
            gone: JudgedBy::default(),
            emptied: None,
        }
    }

    /// Whether the row of `id` is another shard's (ADR-033 §3a). Then this
    /// log's entries change nothing of it: they have no order with that
    /// shard's, and nodes would come to different rows.
    fn is_elsewhere(
        &self,
        store: &CompositionStore,
        id: CompositionId,
    ) -> Result<bool, PersistentStoreError> {
        if self.puts.contains_key(&id) || self.removes.contains(&id) || self.owned.contains(&id) {
            return Ok(false);
        }
        let owner = store.with_storage_locked(|s| s.owner_of(id))?;
        Ok(owner.is_some_and(|shard| shard != self.shard))
    }

    /// Remove the row that `by` found.
    fn remove_by(&mut self, store: &CompositionStore, by: Judged, row: &Composition) {
        let removed = Removed {
            chunks: store.released_with(row),
            counted_in: row.refs_in.unwrap_or(self.shard),
        };
        self.removed.push((by, removed));
        self.remove(row.id);
    }

    /// Whether the shard has given away the part that has `key`.
    fn gave_away(
        &self,
        store: &CompositionStore,
        key: &[u8; 32],
    ) -> Result<bool, PersistentStoreError> {
        let given = store.with_storage_locked(|s| s.given(self.shard))?;
        let has = |part: &GivenPart| key_in_shard_range_bytes32(key, &part.start, &part.end);
        Ok(given.iter().any(has))
    }

    /// The owner and shard of a namespace. First in this batch's staged ones
    /// (ADR-040 Phase 18: a `NamespaceCreate` delta may immediately precede the
    /// Create in the same poll), then in the registered ones.
    fn namespace(
        &self,
        store: &CompositionStore,
        ns: NamespaceId,
    ) -> Option<(kiseki_common::ids::OrgId, ShardId)> {
        let staged = self.namespace_inserts.iter().find(|n| n.id == ns);
        staged
            .map(|n| (n.tenant_id, n.shard_id))
            .or_else(|| store.namespace(ns).map(|n| (n.tenant_id, n.shard_id)))
    }

    /// Current view of a composition, considering in-batch staging
    /// over the durable storage state. A read that failed is not a row that
    /// is gone: a delta judged by it would do something else here than on
    /// the other nodes (I-V2).
    fn view(
        &self,
        store: &CompositionStore,
        id: CompositionId,
    ) -> Result<Option<Composition>, PersistentStoreError> {
        if self.removes.contains(&id) {
            return Ok(None);
        }
        if let Some(comp) = self.puts.get(&id) {
            return Ok(Some(comp.clone()));
        }
        store.with_storage_locked(|s| s.get(id))
    }

    fn put(&mut self, comp: Composition) {
        self.removes.remove(&comp.id);
        self.puts.insert(comp.id, comp);
    }

    /// The object is over, and nothing has its name. Its row stays.
    fn end_by_itself(&mut self, mut row: Composition, at_ms: u64) {
        // What ended before stays as it ended.
        if row.node.replaced_by.is_some() {
            return;
        }
        self.name_ops.push(NameOp::Unbind(row.id));
        row.node.end(row.id, at_ms);
        self.put(row);
    }

    fn remove(&mut self, id: CompositionId) {
        self.puts.remove(&id);
        self.owned.remove(&id);
        self.removes.insert(id);
        self.name_ops.push(NameOp::Unbind(id));
    }

    /// What has a name, object and file, at this point of the batch, as if the changes
    /// staged so far were applied one by one.
    fn name_now(
        &mut self,
        store: &CompositionStore,
        ns: NamespaceId,
        token: &NameToken,
    ) -> Result<Option<(CompositionId, CompositionId)>, PersistentStoreError> {
        self.names.catch_up(store, &self.name_ops)?;
        Ok(self.names.at(store, (ns, *token))?.0)
    }

    /// The object that `name` leads to, if it is a version of `file`.
    fn has_name(
        &mut self,
        store: &CompositionStore,
        ns: NamespaceId,
        name: &NameToken,
        file: CompositionId,
    ) -> Result<Option<CompositionId>, PersistentStoreError> {
        let now = self.name_now(store, ns, name)?;
        Ok(now
            .filter(|(_, has)| *has == file)
            .map(|(object, _)| object))
    }

    /// The name and the node of a Create whose condition holds. Else why it
    /// does nothing, and every node decides that alike.
    fn judge(
        &mut self,
        store: &CompositionStore,
        ns: NamespaceId,
        name: Option<SealedName>,
        node: Node,
        condition: NameCondition,
    ) -> Result<Result<(Option<SealedName>, Node), Outcome>, PersistentStoreError> {
        match (condition, name) {
            (NameCondition::Absent | NameCondition::Is(_), Some(name)) => {
                let now = self.name_now(store, ns, &name.token)?;
                let holds = match condition {
                    NameCondition::Is(object) => now.is_some_and(|(now, _)| now == object),
                    _ => now.is_none(),
                };
                Ok(if holds {
                    Ok((Some(name), node))
                } else {
                    Err(Outcome::Refused)
                })
            }
            // Nothing is called nothing.
            (NameCondition::Is(_), None) => Ok(Err(Outcome::Refused)),
            (NameCondition::Continues { file, from }, _) => {
                self.next_version(store, ns, file, from)
            }
            (_, name) => Ok(Ok((name, node))),
        }
    }

    /// Whether nothing is left to do for a Create: it was applied before the
    /// row went to another shard, or it has a condition, which is not judged
    /// twice. `there`: this store has the object.
    fn applied_before(
        &mut self,
        store: &CompositionStore,
        object: CompositionId,
        there: bool,
        condition: NameCondition,
    ) -> Result<bool, PersistentStoreError> {
        if !there {
            return Ok(false);
        }
        let conditional = condition != NameCondition::Any;
        if !self.is_elsewhere(store, object)? {
            if !conditional {
                return Ok(false);
            }
            // The file may have a later version or another name by now, and
            // what has this one may be another's.
            self.owned.insert(object);
        }
        if conditional {
            let judged = Judged::Change(object.0);
            self.outcomes.push((judged, Outcome::Made));
        }
        Ok(true)
    }

    /// What has the name now keeps its rights list, and the new object `id` gets
    /// that one and not its own delta's (I-Acc7): the list may have changed since
    /// the write was judged. A directory keeps the name, too, unless the new one
    /// is one. Whoever may add to a directory could remove it otherwise, and open
    /// what it closed.
    fn keep_what_is_there(
        &mut self,
        store: &CompositionStore,
        ns: NamespaceId,
        id: CompositionId,
        name: Option<SealedName>,
        mut node: Node,
        condition: NameCondition,
    ) -> Result<Result<(Option<SealedName>, Node), Outcome>, PersistentStoreError> {
        let Some(name) = name else {
            return Ok(Ok((None, node)));
        };
        let there = match self.name_now(store, ns, &name.token)? {
            Some((object, _)) if object != id => self.view(store, object)?,
            _ => None,
        };
        let Some(there) = there else {
            return Ok(Ok((Some(name), node)));
        };
        if there.node.is_directory() && !node.is_directory() {
            if condition != NameCondition::Any {
                return Ok(Err(Outcome::Refused));
            }
            node.rights = None;
            return Ok(Ok((None, node)));
        }
        node.rights = there.node.rights;
        node.judged_by.and(&there.node.judged_by);
        // It is here already and gets the name again: with the list that the
        // file has now, not with the one that it had then.
        if let Some(mut again) = self.view(store, id)? {
            again.node.rights.clone_from(&node.rights);
            again.node.judged_by.and(&node.judged_by);
            self.put(again);
        }
        Ok(Ok((Some(name), node)))
    }

    /// What the next version of `file` gets from the one there is, which has to
    /// be the one it was made `from`. An empty one
    /// that only a CREATE made goes, for nothing would lead to it any more. Any
    /// other has chunks, also if it is empty, and stays as every replaced
    /// object does.
    fn next_version(
        &mut self,
        store: &CompositionStore,
        ns: NamespaceId,
        file: CompositionId,
        from: CompositionId,
    ) -> Result<Result<(Option<SealedName>, Node), Outcome>, PersistentStoreError> {
        self.names.catch_up(store, &self.name_ops)?;
        let Some((in_ns, name, object)) = self.names.file(store, file)? else {
            return Ok(Err(Outcome::Refused));
        };
        if self.is_elsewhere(store, object)? {
            return Ok(Err(Outcome::Elsewhere));
        }
        let row = self.view(store, object)?;
        let Some(row) = row.filter(|row| in_ns == ns && row.node.is_file()) else {
            return Ok(Err(Outcome::Refused));
        };
        if object != from {
            return Ok(Err(Outcome::Outdated));
        }
        if row.size == 0 && row.chunks.is_empty() {
            self.emptied = Some(object);
        }
        self.as_files.insert(ns);
        Ok(Ok((Some(name), row.node)))
    }

    /// Stage a name bind for the hydration batch.
    ///
    /// **Cross-surface seq contract (ADR-047 MF-1 / MF-9):**
    /// `perspective_seq = Some(seq)` engages the per-name LWW guard
    /// at apply time — the bind happens only if `Some(seq) >=
    /// stored_seq` (treating stored `None` as `-∞`). `None` is the
    /// sync-surface stamp: the bind is unconditional and CLEARS the
    /// stored seq. Concretely:
    ///
    /// - **async vs async (same name, different seqs)**: latest seq wins.
    /// - **sync after async**: sync wins (unconditional, raft commit
    ///   order is authoritative); seq stamp cleared.
    /// - **async after sync**: async wins (`None < Some(_)`); seq
    ///   stamp set to incoming.
    /// - **sync after sync**: latest sync wins (raft order).
    ///
    /// The object that has the name until now is marked (ADR-040 §D12). Returns by what the new
    /// one is replaced already: the name stays with a later write. All that can fail does before
    /// anything is staged.
    fn bind_name(
        &mut self,
        store: &CompositionStore,
        ns: NamespaceId,
        name: SealedName,
        id: CompositionId,
        file: CompositionId,
        (perspective_seq, at_ms): (Option<PerspectiveSeq>, u64),
    ) -> Result<Option<CompositionId>, PersistentStoreError> {
        self.names.catch_up(store, &self.name_ops)?;
        let (there, stored) = self.names.at(store, (ns, name.token))?;
        if !lww_accepts_bind(stored, perspective_seq) {
            return Ok(Some(there.map_or(id, |(object, _)| object)));
        }
        if let Some((object, _)) = there.filter(|(object, _)| *object != id) {
            self.end(store, object, (id, at_ms))?;
        }
        self.name_ops.push(NameOp::Bind {
            ns,
            name,
            id,
            file,
            seq: perspective_seq,
        });
        Ok(None)
    }

    /// The object loses its name to `by`. Its row stays for whoever is reading it, until the
    /// shard's leader removes it. One that is [`Self::emptied`] goes now.
    fn end(
        &mut self,
        store: &CompositionStore,
        id: CompositionId,
        (by, at_ms): (CompositionId, u64),
    ) -> Result<(), PersistentStoreError> {
        if self.emptied == Some(id) {
            // The row alone: its successor finds the file by the name.
            self.puts.remove(&id);
            self.owned.remove(&id);
            self.removes.insert(id);
        } else if let Some(mut row) = self.view(store, id)? {
            row.node.end(by, at_ms);
            self.put(row);
        }
        Ok(())
    }
}

/// A name cannot be sealed yet.
const NO_KEY: DeltaOutcome = DeltaOutcome::TransientSkip {
    reason: skip_reason::TENANT_KEY_UNAVAILABLE,
};

/// A later version wrote it. To pass it would lose what it says.
const UNKNOWN_NOTE: DeltaOutcome = DeltaOutcome::TransientSkip {
    reason: skip_reason::RIGHTS_NOTE_UNKNOWN,
};

/// The entry is about a row that went to another shard.
const ELSEWHERE: DeltaOutcome = DeltaOutcome::PermanentSkip {
    reason: skip_reason::ROW_ELSEWHERE,
};

/// Per-poll outcome for a single delta. See ADR-040 §D5.1 + I-CP6.
#[derive(Debug, Clone)]
enum DeltaOutcome {
    /// The state change is staged into the batch (or is a hydrator-
    /// no-op like `Finalize`); advance past this delta.
    Applied,
    /// The delta is structurally un-applyable; advance past it but
    /// log + count via `kiseki_composition_hydrator_skip_total{reason}`.
    PermanentSkip { reason: &'static str },
    /// An upstream condition will clear; do not advance, retry on
    /// next poll.
    TransientSkip { reason: &'static str },
}

/// Default for `KISEKI_HYDRATOR_TRANSIENT_RETRIES` per ADR-040 §D5.1.
pub const DEFAULT_TRANSIENT_RETRY_THRESHOLD: u32 = 100;

fn read_transient_retry_threshold() -> u32 {
    std::env::var("KISEKI_HYDRATOR_TRANSIENT_RETRIES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_TRANSIENT_RETRY_THRESHOLD)
}

/// Default for `KISEKI_HYDRATOR_BATCH` (#231): deltas per poll window
/// — and therefore per atomic `apply_hydration_batch` commit, i.e.
/// the number of deltas amortizing ONE `SyncAll` durability barrier
/// (the barrier itself stays per batch — it is load-bearing for
/// `last_applied_seq` correctness on restart; the lever is
/// amortization, not removal).
///
/// The 2026-06-10 STEP-0 probe
/// (`measure_hydration_apply_cost_vs_batch_size` in
/// `persistent/fjall.rs`) measured the barrier at a constant ~5-7 ms
/// per batch regardless of batch size on `NVMe`, with stage + build +
/// commit all ≤ ~2 µs/delta: total per-delta apply cost is ~55 µs at
/// 100-delta batches, ~9 µs at the old hard-coded 1000 window, and
/// ~4.6 µs at 5000. Raising the window 1000 → 4000 roughly halves the
/// per-delta cost during deep-backlog catch-up.
pub const DEFAULT_HYDRATOR_BATCH: u64 = 4000;

/// Upper clamp for `KISEKI_HYDRATOR_BATCH`. Bounds the single-commit
/// latency (and the staged-batch memory) so an operator setting an
/// absurd window can't make one `apply_hydration_batch` occupy the
/// storage backend for hundreds of milliseconds. At the probe's
/// ~2 µs/delta commit cost, 20 000 deltas ≈ 40 ms of commit + one
/// fsync — the worst-case single-batch latency stays well under the
/// 100 ms poll cadence.
pub const MAX_HYDRATOR_BATCH: u64 = 20_000;

fn read_hydrator_batch() -> u64 {
    std::env::var("KISEKI_HYDRATOR_BATCH")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map_or(DEFAULT_HYDRATOR_BATCH, |v| v.clamp(1, MAX_HYDRATOR_BATCH))
}

/// Polls the Raft delta log and applies composition-create / update /
/// delete records to a follower's local persistent store.
pub struct CompositionHydrator {
    compositions: Arc<CompositionStore>,
    /// Shard this hydrator is bound to. One hydrator instance polls
    /// exactly one shard; the registry spawns N instances for N shards.
    shard_id: ShardId,
    /// Whether the two below were read from the store.
    position_known: bool,
    /// Cache of the durable `last_applied_seq` for `shard_id` so most
    /// polls don't pay a backend read for the meta key. Refreshed on
    /// apply.
    last_applied_cache: SequenceNumber,
    /// Cache of the durable per-shard halt flag (I-CP5b) for
    /// `self.shard_id`, so a halted hydrator skips the poll without
    /// acquiring the storage lock. Was node-global pre-PR-2 of #87.
    halted_cache: bool,
    transient_retry_threshold: u32,
    /// Polls closer together than this count as one retry: a waiting read
    /// makes the loop poll far more often than its interval.
    retry_interval: std::time::Duration,
    /// When a retry was last counted.
    last_retry: Option<std::time::Instant>,
    /// Poll-window size (#231): deltas read — and applied in ONE
    /// atomic backend commit + ONE fsync — per poll. From
    /// `KISEKI_HYDRATOR_BATCH`, clamped to `[1, MAX_HYDRATOR_BATCH]`.
    batch_window: u64,
    /// §D10 metrics surface. Optional so unit tests get no-op behavior.
    metrics: Option<Arc<CompositionMetrics>>,
    /// Opens sealed delta payloads before they are decoded (I-K3, GH
    /// #332). `None` decodes payloads as stored: until phase 5 wires the
    /// codec, production runs without one (owner decision 2026-12-16:
    /// phases 3 to 5 land as one unit).
    codec: Option<Arc<dyn DeltaPayloadCodec>>,
    /// Seals the names Create deltas carry (I-L7). `None` cannot store a
    /// name, so a delta that has one waits.
    names: Option<Arc<dyn NameKeySource>>,
    /// ADR-040 §D6.2: pulls the shard base when the hydrator halts on a
    /// pruned log. `None` keeps the pre-§D6.2 behaviour (halt until an
    /// operator rebuilds).
    base_fetch: Option<crate::base_transfer::BaseFetchFn>,
    /// When the last pull was attempted, for [`BASE_PULL_INTERVAL`].
    last_base_pull: Option<std::time::Instant>,
    /// Since when it waits for another shard ([`Self::waits`]), or when it last
    /// said so.
    waits_since: Option<std::time::Instant>,
}

/// How long a shard waits for another one at a cut before the node says so.
const ROWS_WAIT_ALARM: std::time::Duration = std::time::Duration::from_secs(30);

/// ADR-040 §D6.2: minimum time between two base pulls by one halted
/// hydrator.
pub const BASE_PULL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

impl CompositionHydrator {
    /// Create a new hydrator bound to one shard.
    ///
    /// The store is shared with the gateway (same `Arc`), so
    /// installations performed here are immediately visible to
    /// subsequent gateway reads. Reads `last_applied_seq(shard_id)`
    /// and `halted` from the durable store synchronously to seed the
    /// in-memory caches.
    #[must_use]
    pub fn new(compositions: Arc<CompositionStore>, shard_id: ShardId) -> Self {
        let mut hydrator = Self {
            compositions,
            shard_id,
            position_known: false,
            last_applied_cache: SequenceNumber(0),
            halted_cache: false,
            transient_retry_threshold: read_transient_retry_threshold(),
            retry_interval: std::time::Duration::ZERO,
            last_retry: None,
            batch_window: read_hydrator_batch(),
            metrics: None,
            codec: None,
            names: None,
            base_fetch: None,
            last_base_pull: None,
            waits_since: None,
        };
        hydrator.read_position();
        hydrator
    }

    /// Read where the store is and whether it is halted (per shard, I-CP5b).
    /// What an earlier hydrator stored but did not give is applied again.
    /// Until that has worked nothing is applied: 0 in place of a position
    /// that could not be read would apply the log again from its start.
    fn read_position(&mut self) -> bool {
        if !self.position_known {
            let shard = self.shard_id;
            let read = self.compositions.applied(shard).and_then(|applied| {
                let halted = self.compositions.with_storage_locked(|s| s.halted(shard))?;
                Ok((applied, halted))
            });
            match read {
                Ok((applied, halted)) => {
                    self.last_applied_cache = applied;
                    self.halted_cache = halted;
                    self.position_known = true;
                }
                Err(e) => tracing::error!(
                    shard = %shard.0,
                    error = %e,
                    "composition hydrator: cannot read the store's position; not applying",
                ),
            }
        }
        self.position_known
    }

    /// ADR-040 §D6.2: when halted on a pruned log, pull the shard base
    /// with `fetch` and install it.
    #[must_use]
    pub fn with_base_fetch(mut self, fetch: crate::base_transfer::BaseFetchFn) -> Self {
        self.base_fetch = Some(fetch);
        self
    }

    /// ADR-040 §D6.2: pull the shard base and install it if it closes the
    /// gap. Returns the number of rows installed (0 if nothing was).
    ///
    /// The base `(κ_p, p)` is accepted only if
    /// - `p` is past this hydrator's position, so an install never
    ///   regresses it, and
    /// - `p + 1 >= earliest_visible_seq`, so the retained log continues
    ///   exactly where the base ends and nothing is missing.
    ///
    /// The install is one atomic batch with `last_applied_seq = p` and the
    /// halt cleared (`install_shard_base`).
    async fn try_install_base<L: LogOps + ?Sized>(&mut self, log: &L) -> u64 {
        let Some(fetch) = self.base_fetch.clone() else {
            return 0;
        };
        if self
            .last_base_pull
            .is_some_and(|t| t.elapsed() < BASE_PULL_INTERVAL)
        {
            return 0;
        }
        let shard_id = self.shard_id;
        let Some(born) = self.born(log).await else {
            return 0;
        };
        let base_from = self
            .compositions
            .with_storage_locked(|s| s.base_from(shard_id));
        let Ok(base_from) = base_from else {
            return 0;
        };
        if self.awaits_its_rows(log, &born).await {
            return 0;
        }
        self.last_base_pull = Some(std::time::Instant::now());
        let useful = match log.earliest_visible_seq(shard_id).await {
            Ok(e) => {
                e.0.saturating_sub(1)
                    .max(self.last_applied_cache.0 + 1)
                    .max(base_from.0)
            }
            Err(e) => {
                tracing::warn!(shard = %shard_id.0, error = %e, "composition hydrator: earliest_visible_seq failed; no base pulled");
                return 0;
            }
        };
        let base = match fetch(shard_id, SequenceNumber(useful)).await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(shard = %shard_id.0, error = %e, "composition hydrator: shard base pull failed; still halted");
                return 0;
            }
        };
        let p = base.last_applied;
        if p.0 <= self.last_applied_cache.0 || p < base_from {
            tracing::warn!(shard = %shard_id.0, base = p.0, at = self.last_applied_cache.0, "composition hydrator: pulled base is not ahead of us; not installed");
            return 0;
        }
        let earliest = match log.earliest_visible_seq(shard_id).await {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(shard = %shard_id.0, error = %e, "composition hydrator: earliest_visible_seq failed; base not installed");
                return 0;
            }
        };
        if earliest.0 > p.0.saturating_add(1) {
            tracing::warn!(shard = %shard_id.0, base = p.0, earliest = earliest.0, "composition hydrator: pulled base ends before the retained log starts; not installed");
            return 0;
        }
        // The pull took a while.
        if self.awaits_its_rows(log, &born).await {
            return 0;
        }
        // I-SF5: the log of a shard that comes from a split does not have the
        // bytes of the small objects from before that.
        if !born.is_empty() {
            if let Err(e) = log.owe_payloads(shard_id, p) {
                tracing::warn!(shard = %shard_id.0, error = %e, "composition hydrator: cannot note that bytes are missing; base not installed");
                return 0;
            }
        }
        let rows = base.compositions.len() as u64;
        self.compositions
            .applying(shard_id, self.last_applied_cache);
        let namespaces = base.namespaces.clone();
        let installed = self
            .compositions
            .with_storage_locked(|s| s.install_shard_base(base, &born));
        if let Err(e) = installed {
            tracing::error!(shard = %shard_id.0, error = %e, "composition hydrator: shard base install failed; still halted");
            return 0;
        }
        for ns in namespaces {
            self.compositions.add_namespace(ns);
        }
        self.compositions.base_installed(shard_id);
        self.compositions.set_applied(shard_id, p);
        self.last_applied_cache = p;
        self.halted_cache = false;
        if let Some(m) = self.metrics.as_ref() {
            m.hydrator_base_installs_total.inc();
            m.set_shard_stalled(shard_id, false);
        }
        tracing::warn!(shard = %shard_id.0, base = p.0, rows, "composition hydrator: installed a shard base after a halt on a pruned log; resuming at base + 1 (ADR-040 §D6.2)");
        rows.max(1)
    }

    /// Test seam: pin the poll-window size directly, bypassing the
    /// `KISEKI_HYDRATOR_BATCH` env read. Env mutation in tests races
    /// under plain `cargo test` threads (the Coverage lane runs
    /// llvm-cov without nextest's process-per-test isolation) — use
    /// this instead of `std::env::set_var`. Clamped like the env path.
    #[must_use]
    pub fn with_batch_window(mut self, window: u64) -> Self {
        self.batch_window = window.clamp(1, MAX_HYDRATOR_BATCH);
        self
    }

    /// Count at most one transient retry per `interval`.
    #[must_use]
    pub fn with_retry_interval(mut self, interval: std::time::Duration) -> Self {
        self.retry_interval = interval;
        self
    }

    /// Open every decoded payload with `codec` first (I-K3).
    #[must_use]
    pub fn with_codec(mut self, codec: Arc<dyn DeltaPayloadCodec>) -> Self {
        self.codec = Some(codec);
        self
    }

    /// Seal hydrated names with keys from `names` (I-L7).
    #[must_use]
    pub fn with_name_keys(mut self, names: Arc<dyn NameKeySource>) -> Self {
        self.names = Some(names);
        self
    }

    /// Decode a Create delta and seal the name it carries for the tenant
    /// that owns the namespace, as the gateway does on lookup.
    async fn open_create(
        &self,
        store: &CompositionStore,
        staging: &Staging,
        delta: &Delta,
    ) -> Result<CreateRow, DeltaOutcome> {
        // ADR-047 hot-path timer (hydrator.decode_payload) — per-delta
        // create-payload decode (postcard). Per the escalation this is
        // a candidate for the unattributed hydrator-apply cost on
        // followers.
        let decoded = kiseki_tracing::hot_span!("hydrator.decode_payload", {
            decode_create(&delta.payload.ciphertext)
        });
        let Some((create, rest)) = decoded else {
            return Err(DeltaOutcome::PermanentSkip {
                reason: "create_payload_decode",
            });
        };
        let rights = RightsNote::read(rest).map_err(|_| UNKNOWN_NOTE)?;
        let (id, namespace_id, size, name, lens, perspective_seq, create, written_ms) = create;
        let namespace = staging.namespace(store, namespace_id);
        let condition = create.as_ref().map(|c| c.condition).unwrap_or_default();
        let mut create = create.unwrap_or_default();
        let content_type = create.content_type.take();
        let mut node = Node::default();
        let (name, content_type) = match (name, content_type) {
            (None, None) if rights.list.is_none() => (None, None),
            (name, content_type) => {
                // The row's own tenant if the namespace is not registered.
                let tenant = if let Some(n) = namespace {
                    Some(n.0)
                } else {
                    let row = staging.view(store, id);
                    row.map_err(|e| lookup_failed(&e))?.map(|c| c.tenant_id)
                };
                let Some(tenant) = tenant else {
                    return Err(DeltaOutcome::TransientSkip {
                        reason: "namespace_not_registered",
                    });
                };
                let key = self.name_key(tenant).await?;
                let name = name.map(|n| store.seal_name(namespace_id, &n, key.as_ref()));
                let attribute = |t: &str| key.seal_attribute(id, t);
                let content_type = content_type.as_deref().map(attribute);
                match name.transpose().and_then(|name| {
                    node = Node::of(create, attribute)?;
                    let seal = |list| SealedRights::seal(list, id.0, key.as_ref());
                    node.rights = rights.list.as_ref().map(seal).transpose()?;
                    Ok((name, content_type.transpose()?))
                }) {
                    Ok(sealed) => sealed,
                    Err(e) => {
                        tracing::warn!(
                            shard = %self.shard_id.0,
                            comp_id = %id.0,
                            error = %e,
                            "composition hydrator: cannot seal a name; will retry",
                        );
                        return Err(NO_KEY);
                    }
                }
            }
        };
        node.at_ms = written_ms.max(rights.at_ms.unwrap_or(0));
        node.judged_by = rights.judged_by;
        Ok(CreateRow {
            id,
            namespace_id,
            namespace,
            size,
            name,
            content_type,
            chunk_plaintext_lens: lens,
            perspective_seq,
            node,
            condition,
        })
    }

    async fn name_key(
        &self,
        tenant: kiseki_common::ids::OrgId,
    ) -> Result<Arc<dyn crate::naming::NameKey>, DeltaOutcome> {
        let Some(names) = self.names.as_ref() else {
            return Err(NO_KEY);
        };
        names.name_key(tenant).await.map_err(|e| match e {
            DeltaCodecError::TenantShredded => DeltaOutcome::PermanentSkip {
                reason: skip_reason::TENANT_SHREDDED,
            },
            _ => NO_KEY,
        })
    }

    /// Decode a Rename or a Delete by name, and seal its names.
    async fn open_change(
        &self,
        store: &CompositionStore,
        staging: &Staging,
        delta: &Delta,
    ) -> Result<ChangeRow, DeltaOutcome> {
        let payload = &delta.payload.ciphertext;
        let undecodable = DeltaOutcome::PermanentSkip {
            reason: "named_change_payload_decode",
        };
        let Ok((change, note)) = postcard::take_from_bytes::<NamedChange>(payload) else {
            return Err(undecodable);
        };
        let note = RightsNote::read(note).map_err(|_| UNKNOWN_NOTE)?;
        let what = match (delta.header.operation, &change.to, &note.list) {
            (OperationType::SetAttribute, None, Some(_)) => Change::Rights {
                replaces: note.replaces,
            },
            (OperationType::SetAttribute, ..) => return Err(undecodable),
            _ => Change::Name { over: note.over },
        };
        let stays = note.stays.then_some(if change.name.is_empty() {
            Stays::ThisObject
        } else {
            Stays::WhatHasTheName
        });
        let ns = change.namespace_id;
        let Some((tenant, _)) = staging.namespace(store, ns) else {
            return Err(DeltaOutcome::TransientSkip {
                reason: "namespace_not_registered",
            });
        };
        let key = self.name_key(tenant).await?;
        let seal = |name: &str| store.seal_name(ns, name, key.as_ref());
        let sealed = seal(&change.name).and_then(|name| {
            let to = change.to.as_deref().map(seal).transpose()?;
            let seal = |list| SealedRights::seal(list, change.id, key.as_ref());
            Ok((name, to, note.list.as_ref().map(seal).transpose()?))
        });
        match sealed {
            Ok((name, to, rights)) => Ok(ChangeRow {
                what,
                rights,
                judged_by: note.judged_by,
                at_ms: note.at_ms.unwrap_or(0),
                stays,
                id: change.id,
                ns,
                file: change.file,
                name,
                to,
            }),
            Err(e) => {
                tracing::warn!(error = %e, "composition hydrator: cannot seal a name; will retry");
                Err(NO_KEY)
            }
        }
    }

    /// Open `delta`'s payload when the hydrator will decode it. `Ok(None)`:
    /// use `delta` as stored (no codec, or an operation the hydrator does
    /// not decode). `Err`: the outcome for a payload that cannot be
    /// opened (I-CP6): an unavailable key or a payload that does not
    /// authenticate stalls, a shredded tenant or an unsealed payload is a
    /// permanent skip.
    async fn open_payload(&self, delta: &Delta) -> Result<Option<Delta>, DeltaOutcome> {
        let Some(codec) = self.codec.as_ref() else {
            return Ok(None);
        };
        if !matches!(
            delta.header.operation,
            OperationType::Create
                | OperationType::Update
                | OperationType::Delete
                | OperationType::Rename
                | OperationType::SetAttribute
                | OperationType::NamespaceCreate
                | OperationType::MigrateChunkLocations
        ) {
            return Ok(None);
        }
        match codec
            .open(delta.header.tenant_id, &delta.payload.ciphertext)
            .await
        {
            Ok(plaintext) => {
                let mut opened = delta.clone();
                opened.payload.ciphertext = plaintext;
                Ok(Some(opened))
            }
            Err(DeltaCodecError::KeyUnavailable) => Err(DeltaOutcome::TransientSkip {
                reason: skip_reason::TENANT_KEY_UNAVAILABLE,
            }),
            Err(DeltaCodecError::TenantShredded) => Err(DeltaOutcome::PermanentSkip {
                reason: skip_reason::TENANT_SHREDDED,
            }),
            // Every node sees the same bytes.
            Err(DeltaCodecError::NotSealed) => Err(DeltaOutcome::PermanentSkip {
                reason: skip_reason::UNSEALED,
            }),
            // Other nodes may have the right key: passing it would lose an
            // acknowledged write here.
            Err(DeltaCodecError::Undecryptable) => Err(DeltaOutcome::TransientSkip {
                reason: skip_reason::UNDECRYPTABLE,
            }),
        }
    }

    /// Attach the §D10 metrics surface. Subsequent polls emit
    /// `apply_duration` / `last_applied_seq{shard}` /
    /// `skip_total{reason}` / `stalled`. The runtime constructs one
    /// shared `CompositionMetrics` and clones the Arc into both the
    /// hydrator and the persistent storage.
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<CompositionMetrics>) -> Self {
        // If we boot already halted, surface the stalled gauge
        // immediately — the alarm should fire on a halted-at-startup
        // process before any poll runs.
        if self.halted_cache {
            metrics.set_shard_stalled(self.shard_id, true);
        }
        // Same for last_applied: surface the durable seq right away
        // so dashboards don't show 0 between boot and first apply.
        // Shard label is unknown at this point (per-shard gauge is set
        // on first poll), so this is a no-op until poll runs.
        self.metrics = Some(metrics);
        self
    }

    /// Last applied sequence number (cached; durable copy is in the
    /// store's `meta.last_applied_seq`).
    #[must_use]
    pub fn last_applied(&self) -> SequenceNumber {
        self.last_applied_cache
    }

    /// Whether the hydrator is in halt mode (cached).
    #[must_use]
    pub fn halted(&self) -> bool {
        self.halted_cache
    }

    /// Poll this hydrator's bound shard for new deltas and apply
    /// them. Returns the number of state changes that committed in
    /// this poll. Errors are swallowed and logged at debug —
    /// hydration is best-effort, the next poll retries.
    ///
    /// The function is one logical sequence (read deltas → gap-detect
    /// → stage each delta → apply atomic batch → refresh caches) and
    /// doesn't decompose cleanly. Splitting would obscure the data
    /// flow more than it would help.
    #[allow(clippy::too_many_lines)]
    pub async fn poll<L: LogOps + ?Sized>(&mut self, log: &L) -> u64 {
        let shard_id = self.shard_id;
        if !self.read_position() {
            return 0;
        }
        self.was_given_rows();
        // Also while it is halted: what a pin kept has to go with it.
        if self.compositions.pinned().any(shard_id) {
            match log.pins_here(shard_id).await {
                Ok(pins) => {
                    self.compositions
                        .pinned()
                        .keep(shard_id, &pins, std::time::Instant::now());
                }
                Err(e) => {
                    tracing::debug!(error = %e, shard = %shard_id.0, "composition hydrator: no pins read");
                }
            }
        }
        // Cheap cache check; the durable flag was read into halted_cache
        // either at boot or by the prior poll's commit.
        if self.halted_cache {
            // ADR-040 §D6.2: a halted hydrator with a fetcher pulls the
            // shard base instead of waiting for an operator.
            if self.base_fetch.is_some() {
                return self.try_install_base(log).await;
            }
            // Throttled error log every ~60 s — implementer can refine
            // with a proper rate limiter; for now we'll let runtime-
            // owned tracing handle suppression.
            tracing::error!(
                shard = %shard_id.0,
                last_applied = self.last_applied_cache.0,
                "composition hydrator: halted (compaction outran us); operator must wipe metadata directory + restart",
            );
            return 0;
        }

        let from = SequenceNumber(self.last_applied_cache.0.saturating_add(1));
        // A shard that comes from this one is further here than this one.
        let base_from = self
            .compositions
            .with_storage_locked(|s| s.base_from(shard_id));
        match base_from {
            Ok(cut) if cut > self.last_applied_cache => {
                return self.enter_halt_mode(shard_id, from.0, cut.0 + 1);
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(shard = %shard_id.0, error = %e, "composition hydrator: cannot read the store; will retry");
                return 0;
            }
        }
        // Bounded batch to keep backend commit duration reasonable.
        // Window size = `KISEKI_HYDRATOR_BATCH` (#231): all deltas in
        // the window land in ONE atomic backend commit + ONE fsync, so
        // a bigger window amortizes the constant ~5-7 ms durability
        // barrier across more deltas during deep-backlog catch-up.
        let to = SequenceNumber(from.0.saturating_add(self.batch_window.saturating_sub(1)));

        let mut deltas = match log
            .read_deltas(ReadDeltasRequest { shard_id, from, to })
            .await
        {
            Ok(d) => d,
            Err(e) => {
                tracing::debug!(error=%e, shard=%shard_id.0, "composition hydrator: read_deltas failed");
                return 0;
            }
        };

        // I-V4: asked after the deltas were read, so no pin is at a position that is
        // among them without being seen. One that comes later is at the last or beyond.
        let held = match log.pins_here(shard_id).await {
            Ok(pins) => self.compositions.with_storage_locked(|store| {
                let applied = self.last_applied_cache;
                let pinned = self.compositions.pinned();
                pinned.hold(shard_id, applied, &pins, std::time::Instant::now(), store)
            }),
            Err(e) => {
                tracing::debug!(error = %e, shard = %shard_id.0, "composition hydrator: no pins read");
                return 0;
            }
        };
        match held {
            Ok(None) => {}
            Ok(Some(stop)) => deltas.retain(|d| d.header.sequence <= stop),
            Err(e) => {
                tracing::warn!(error = %e, shard = %shard_id.0, "composition hydrator: the state of a read pin is not kept; will retry");
                return 0;
            }
        }

        // §D6.3 gap detection (amended for issue #87, 2026-05-19).
        // Halt only on *positive* evidence of compaction:
        //   - non-empty response whose first delta's seq > expected
        //     (we see a delta at S without S-1; S-1 was GC'd), or
        //   - empty response AND `earliest_visible_seq > from`
        //     (the log itself reports its lowest visible seq is past
        //     our expected next).
        // The pre-amendment rule "empty + tip > last_applied" fired
        // on benign states (snapshot install, fresh shards on busy
        // nodes, append-vs-read races) and turned a per-shard
        // transient into a cluster-wide read 503 via the node-global
        // halt flag.
        if let Some(first) = deltas.first() {
            if first.header.sequence.0 > from.0 {
                match self.born(log).await {
                    Some(born) if !self.awaits_its_rows(log, &born).await => {}
                    _ => return 0,
                }
                return self.enter_halt_mode(shard_id, from.0, first.header.sequence.0);
            }
        } else {
            // Empty response: only halt if the log actively confirms
            // a compaction-gap via earliest_visible_seq. `tip` alone
            // is not sufficient — see test
            // `hydrator_does_not_halt_on_advanced_tip_without_compaction_evidence`.
            if let Ok(earliest) = log.earliest_visible_seq(shard_id).await {
                if earliest.0 > from.0 {
                    match self.born(log).await {
                        Some(born) if !self.awaits_its_rows(log, &born).await => {}
                        _ => return 0,
                    }
                    return self.enter_halt_mode(shard_id, from.0, earliest.0);
                }
            }
            // Either `earliest_visible_seq` failed (transient log
            // error) or the log says nothing has been GC'd past us.
            // Both are non-halt states; retry on the next poll.
            return 0;
        }

        tracing::debug!(
            count = deltas.len(),
            from = from.0,
            "composition hydrator: read deltas",
        );

        let store: &CompositionStore = self.compositions.as_ref();

        let prior_stuck_state =
            store.with_storage_locked(|s| s.stuck_state(shard_id).ok().flatten());

        let mut staging = Staging::new(shard_id);
        let mut last_applied_in_batch = self.last_applied_cache;
        let mut applied_count: u64 = 0;
        let mut new_stuck_state: Option<(SequenceNumber, u32)> = None;
        let mut stop_at_first_transient = false;

        for delta in &deltas {
            if stop_at_first_transient {
                break;
            }
            // I-V2: the store is the fold of the log without a gap. What
            // comes before one is stored, and the next poll starts at it.
            if !hydrator_admits(last_applied_in_batch.0, delta.header.sequence.0) {
                tracing::error!(
                    shard = %shard_id.0,
                    applied = last_applied_in_batch.0,
                    next = delta.header.sequence.0,
                    "composition hydrator: the log's answer has a gap; not applying past it",
                );
                break;
            }
            let outcome = match self.open_payload(delta).await {
                Err(skip) => skip,
                Ok(opened) => {
                    let delta = opened.as_ref().unwrap_or(delta);
                    match delta.header.operation {
                        OperationType::Create => {
                            match self.open_create(store, &staging, delta).await {
                                Ok(row) => stage_create(store, &mut staging, delta, row),
                                Err(skip) => skip,
                            }
                        }
                        OperationType::Update => stage_update(store, &mut staging, delta),
                        OperationType::Delete
                            if delta.payload.ciphertext.len() == COMPOSITION_DELETE_PAYLOAD_LEN =>
                        {
                            stage_delete(store, &mut staging, delta)
                        }
                        OperationType::Delete
                        | OperationType::Rename
                        | OperationType::SetAttribute => {
                            match self.open_change(store, &staging, delta).await {
                                Ok(change) => stage_change(store, &mut staging, change),
                                Err(skip) => skip,
                            }
                        }
                        OperationType::NamespaceCreate => {
                            stage_namespace_create(&mut staging, delta)
                        }
                        OperationType::MigrateChunkLocations => {
                            stage_migrate_chunk_locations(store, &mut staging, delta)
                        }
                        // Finalize isn't installed by the hydrator, and a
                        // ShardBirth's rows came with the cut. Treat as
                        // Applied so the seq advances and we don't
                        // infinite-loop.
                        OperationType::Finalize
                        | OperationType::ShardBirth
                        | OperationType::Nothing => DeltaOutcome::Applied,
                        // Alone, after all that comes before it.
                        OperationType::ShardCut
                        | OperationType::ShardLeave
                        | OperationType::ShardJoin
                            if last_applied_in_batch != self.last_applied_cache =>
                        {
                            break;
                        }
                        OperationType::ShardLeave => match CutNote::of(delta) {
                            Some(note) => return self.leave(note.child, delta.header.sequence),
                            None => DeltaOutcome::TransientSkip {
                                reason: skip_reason::CUT_UNREADABLE,
                            },
                        },
                        OperationType::ShardJoin => match JoinNote::of(delta) {
                            Some(note) => {
                                return self.take_rows(log, &note, delta.header.sequence).await
                            }
                            None => DeltaOutcome::TransientSkip {
                                reason: skip_reason::CUT_UNREADABLE,
                            },
                        },
                        OperationType::ShardCut => match CutNote::of(delta) {
                            Some(note) => return self.give_rows(log, &note, delta.header.sequence),
                            None => DeltaOutcome::TransientSkip {
                                reason: skip_reason::CUT_UNREADABLE,
                            },
                        },
                    }
                }
            };
            match outcome {
                DeltaOutcome::Applied => {
                    last_applied_in_batch = delta.header.sequence;
                    applied_count += 1;
                }
                DeltaOutcome::PermanentSkip { reason } => {
                    tracing::warn!(
                        reason,
                        seq = delta.header.sequence.0,
                        "composition hydrator: permanent skip",
                    );
                    if let Some(ref m) = self.metrics {
                        m.hydrator_skip_total.with_label_values(&[reason]).inc();
                    }
                    last_applied_in_batch = delta.header.sequence;
                }
                DeltaOutcome::TransientSkip { reason } => {
                    let (current_at, current_retries) = match prior_stuck_state {
                        Some((s, r)) if s == delta.header.sequence => {
                            if applied_count == 0
                                && last_applied_in_batch == self.last_applied_cache
                                && self
                                    .last_retry
                                    .is_some_and(|t| t.elapsed() < self.retry_interval)
                            {
                                return 0;
                            }
                            (s, r)
                        }
                        _ => (delta.header.sequence, 0),
                    };
                    self.last_retry = Some(std::time::Instant::now());
                    let new_retries = current_retries.saturating_add(1);
                    // I-CP6 (amended 2026-12-15, G35c): never advance
                    // past a transient skip. Past the retry budget,
                    // alarm (stalled gauge + error log, once at the
                    // crossing) and keep retrying; advancing would lose
                    // an acknowledged write once the log is pruned.
                    if new_retries >= self.transient_retry_threshold {
                        if new_retries == self.transient_retry_threshold {
                            tracing::error!(
                                reason,
                                seq = current_at.0,
                                retries = new_retries,
                                "composition hydrator: retry budget spent — stalled, still retrying; NOT advancing (I-CP6)",
                            );
                        }
                        if let Some(ref m) = self.metrics {
                            m.set_shard_stalled(self.shard_id, true);
                        }
                    } else {
                        tracing::debug!(
                            reason,
                            seq = current_at.0,
                            retries = new_retries,
                            "composition hydrator: transient skip — will retry",
                        );
                    }
                    new_stuck_state = Some((current_at, new_retries));
                    stop_at_first_transient = true;
                }
            }
        }

        // Build the batch. Stuck state semantics:
        //   - Some(Some(_)): we just stuck → record it.
        //   - Some(None): no stuck state → clear (we made forward progress).
        let stuck_state_update = if stop_at_first_transient {
            Some(new_stuck_state)
        } else {
            // No transient skip blocked us → clear any prior stuck
            // state. (If there was none, this is a no-op.) A stall
            // alarm clears with it, unless the shard is halted.
            if prior_stuck_state.is_some() && !self.halted_cache {
                if let Some(ref m) = self.metrics {
                    m.set_shard_stalled(self.shard_id, false);
                }
            }
            Some(None)
        };

        // ADR-040 Phase 18 — apply staged namespaces to the in-memory
        // CompositionStore wrapper BEFORE the storage batch commits.
        // The namespace map lives on the wrapper (not the per-
        // composition durable layer), so subsequent Create deltas in
        // the same poll see the registered namespace via
        // `store.namespace(...)`. `add_namespace` is idempotent —
        // re-applying the same NamespaceCreate after a hydrator
        // restart is safe (it overwrites with identical metadata).
        let namespace_inserts = std::mem::take(&mut staging.namespace_inserts);
        for ns in &namespace_inserts {
            store.add_namespace(ns.clone());
        }

        let puts: Vec<Composition> = staging.puts.into_values().collect();
        let removes: Vec<CompositionId> = staging.removes.into_iter().collect();
        // Collect the ids the LRU read-cache must drop before we move
        // `puts` / `removes` into the batch. Followers serve reads
        // through the same `CompositionStore::get` path the leader
        // does, so a stale post-Update cache entry would let a
        // follower hand back the pre-Update version forever.
        let touched_ids: Vec<CompositionId> = puts
            .iter()
            .map(|c| c.id)
            .chain(removes.iter().copied())
            // Stored before this batch and created again: a retried
            // completion. Its held row goes like any other.
            .chain(staging.owned.iter().copied())
            .collect();
        let batch = HydrationBatch {
            shard_id,
            puts,
            removes,
            owned: staging.owned.into_iter().collect(),
            name_ops: staging.name_ops,
            namespaces: namespace_inserts,
            new_last_applied_seq: last_applied_in_batch,
            stuck_state: stuck_state_update,
            halted: None,
            migrated_chunk_evictions: std::mem::take(&mut staging.migrated_chunk_evictions),
            gone: staging.gone,
            as_files: staging.as_files.into_iter().collect(),
        };

        // §D10: time the atomic backend commit, labeled by shard. The
        // storage backend separately tracks commit errors
        // (`store_commit_errors_total`) so we don't need to here.
        let timer = self.metrics.as_ref().map(|m| {
            m.hydrator_apply_duration
                .with_label_values(&[&shard_id.0.to_string()])
                .start_timer()
        });
        // Apply the batch AND invalidate the LRU read-cache for every
        // touched composition id while the storage `Mutex` is still
        // held. Doing the invalidation inside the closure (rather than
        // after `with_storage_locked` returns) closes the brief
        // read-staleness window where the storage backend already
        // holds the post-batch values but the LRU still has a
        // pre-batch entry. Same lock-ordering invariant the
        // leader-side mutators (`update`, `delete`, `rename`) follow.
        // Capture the eviction list before `batch` moves into the
        // closure. Empty on every pre-ADR-048 batch (the common
        // case). Invoked after the storage commit so a failed batch
        // doesn't release chunks that are still hot-tier-only.
        let migrated_for_eviction = batch.migrated_chunk_evictions.clone();
        store.hydration().note_outcomes(staging.outcomes);
        store.hydration().note_removed(staging.removed);
        store.applying(shard_id, self.last_applied_cache);
        let apply_result = store.with_storage_locked(|s| {
            // ADR-047 hot-path timer (hydrator.persistent_apply_batch)
            // — the backend's atomic commit. On fjall this is one
            // memtable batch flush; the existing
            // `hydrator_apply_duration` histogram covers the closure
            // outer cost (Mutex acquisition + cache invalidation),
            // this finer timer pins the storage call alone so the
            // mutex-hold-time vs storage-commit-time split is direct.
            let r = kiseki_tracing::hot_span!("hydrator.persistent_apply_batch", {
                s.apply_hydration_batch(batch)
            });
            if r.is_ok() {
                for id in &touched_ids {
                    store.invalidate_cache(*id);
                    // P4 (#226): the delta for this id is now durable —
                    // drain the volatile overlay row so a stale pending
                    // value can't shadow later Update/Delete deltas
                    // applied through the storage backend. Keyed by
                    // comp_id (NOT name): a newer pending bind on the
                    // same name survives (LWW).
                    store.drain_pending(*id);
                }
                // Not before: who sees the position relies on all of that.
                store.set_applied(shard_id, last_applied_in_batch);
            }
            r
        });
        drop(timer); // Stop the histogram timer before logging.
        if let Err(e) = apply_result {
            // Commit failed (disk full, backend I/O error, etc.). Don't
            // advance the cache; next poll retries. The store commit
            // error counter was already incremented by the storage
            // layer's record_commit_error helper.
            tracing::warn!(error=%e, "composition hydrator: apply batch failed");
            return 0;
        }

        // ADR-048 §"Hot-tier eviction" — drop the migrated chunks'
        // hot-tier refcount NOW that the cold-tier metadata flip is
        // durable. The sink is wired by the gateway; tests run with
        // no sink and this is a no-op. I-SE4.
        if !migrated_for_eviction.is_empty() {
            self.compositions
                .invoke_eviction_sink(&migrated_for_eviction);
        }

        // Refresh in-memory caches from the durable state we just
        // committed. Keeps the next poll's gap-detection rule honest.
        self.last_applied_cache = last_applied_in_batch;
        if let Some(ref m) = self.metrics {
            m.hydrator_last_applied_seq
                .with_label_values(&[&shard_id.0.to_string()])
                .set(i64::try_from(last_applied_in_batch.0).unwrap_or(i64::MAX));
        }

        if applied_count > 0 {
            tracing::info!(
                applied = applied_count,
                last_applied = self.last_applied_cache.0,
                "composition hydrator: installed compositions from log",
            );
        }
        applied_count
    }

    /// The splits this shard comes from. `None`: not to be learnt now.
    /// The shards that this one comes from. `None`: that cannot be told now.
    async fn born(&self, log: &(impl LogOps + ?Sized)) -> Option<Vec<Born>> {
        let born = log.shard_health(self.shard_id).await.ok()?.born;
        // Nobody waits for one whose log is gone. What is still here of it could be older than
        // a base that comes now, or be in its way (ADR-034 §2b).
        for of in born.iter().map(|b| b.of) {
            if log.closed(of).is_none() {
                continue;
            }
            let store = &self.compositions;
            if let Err(e) = store.with_storage_locked(|s| s.drop_closed(of)) {
                tracing::warn!(shard = %of.0, error = %e, "composition hydrator: what is left of a closed shard cannot be dropped; will retry");
                return None;
            }
            store.dropped(of);
        }
        Some(born)
    }

    /// The log cut this shard: hand the rows of the part over (ADR-033 §3a).
    fn give_rows(
        &mut self,
        log: &(impl LogOps + ?Sized),
        note: &CutNote,
        cut: SequenceNumber,
    ) -> u64 {
        let part = GivenPart {
            from: self.shard_id,
            to: note.child,
            start: note.start,
            end: note.end,
            cut,
            at: Some(cut),
        };
        // I-SF5: if bytes of small objects are missing here, some may be those of
        // the rows that go. From now on the new shard's members are asked.
        if log.payloads_owed(part.from).is_some() {
            if let Err(e) = log.owe_payloads(part.to, cut) {
                self.waits(&format!(
                    "for shard {}, to note there that small objects' bytes are missing: {e}",
                    part.to.0
                ));
                return 0;
            }
        }
        let store: &CompositionStore = self.compositions.as_ref();
        store.applying(part.from, self.last_applied_cache);
        store.applying(part.to, SequenceNumber(0));
        if let Err(e) = store.with_storage_locked(|s| s.give_rows(&part)) {
            tracing::warn!(shard = %part.from.0, to = %part.to.0, error = %e, "composition hydrator: rows not given to the new shard; will retry");
            return 0;
        }
        store.clear_cache();
        // This order: who sees the cut applied in the old shard finds the new
        // one's position ([`Self::awaits_its_rows`]).
        store.set_applied(part.to, cut);
        store.set_applied(part.from, cut);
        self.last_applied_cache = cut;
        if let Some(m) = &self.metrics {
            m.set_shard_stalled(part.from, false);
        }
        self.waits_since = None;
        tracing::info!(shard = %part.from.0, to = %part.to.0, cut = cut.0, "composition hydrator: gave the rows of a part to the new shard");
        1
    }

    /// The log gave all of this shard to `into` (ADR-034 §2a). The rows stay
    /// here until that one's hydrator takes them. A reader has to learn at once
    /// that it must ask there too.
    fn leave(&mut self, into: ShardId, cut: SequenceNumber) -> u64 {
        let part = GivenPart::whole(self.shard_id, into, cut, None);
        let store: &CompositionStore = self.compositions.as_ref();
        store.applying(self.shard_id, self.last_applied_cache);
        if let Err(e) = store.with_storage_locked(|s| s.give_rows(&part)) {
            tracing::warn!(shard = %self.shard_id.0, into = %into.0, error = %e, "composition hydrator: merge not noted; will retry");
            return 0;
        }
        store.set_applied(self.shard_id, cut);
        self.last_applied_cache = cut;
        1
    }

    /// The log joined another shard to this one: take its rows, once this node
    /// has all of them (ADR-034 §2a).
    async fn take_rows(
        &mut self,
        log: &(impl LogOps + ?Sized),
        note: &JoinNote,
        at: SequenceNumber,
    ) -> u64 {
        let store = Arc::clone(&self.compositions);
        let (from, to) = (note.from, self.shard_id);
        let seen = store.with_storage_locked(|s| {
            let given = s.given(from)?;
            let given = given.iter().find(|part| part.cut == note.cut);
            Ok::<_, PersistentStoreError>((given.map(|part| part.at), s.last_applied_seq(to)?))
        });
        let given = match seen {
            // Taken, but it may not be durable yet.
            Ok((_, here)) if here >= at => Some(None),
            Ok((given, _)) => given,
            Err(e) => {
                tracing::warn!(shard = %to.0, error = %e, "composition hydrator: cannot read the store; will retry");
                return 0;
            }
        };
        let late = self
            .waits_since
            .is_some_and(|t| t.elapsed() >= ROWS_WAIT_ALARM);
        match given {
            Some(None) => {}
            None if log.closed(from).is_none()
                && (!late || log.shard_health(from).await.is_ok()) =>
            {
                let (from, cut) = (from.0, note.cut.0);
                self.waits(&format!(
                    "for shard {from} to be at {cut}, to take its rows"
                ));
                return 0;
            }
            // They went where the base of that shard came from, or that shard
            // is not here.
            Some(Some(_)) | None => {
                if let Err(e) = store.with_storage_locked(|s| s.need_base(to, at)) {
                    tracing::warn!(shard = %to.0, error = %e, "composition hydrator: cannot note that a base is needed; will retry");
                }
                return 0;
            }
        }
        // I-SF5: as in [`Self::give_rows`].
        if log.payloads_owed(from).is_some() {
            if let Err(e) = log.owe_payloads(to, at) {
                self.waits(&format!(
                    "to note that small objects' bytes are missing: {e}"
                ));
                return 0;
            }
        }
        let part = GivenPart::whole(from, to, note.cut, Some(at));
        store.applying(to, self.last_applied_cache);
        // A base can have come to the other shard since `given` was read. If it
        // is from behind the join, its rows are not here.
        let took = store.with_storage_locked(|s| {
            let gone = |g: &GivenPart| g.cut == part.cut && g.at.is_some();
            if s.last_applied_seq(to)? < at && s.given(from)?.iter().any(gone) {
                return Ok(false);
            }
            s.give_rows(&part).map(|()| true)
        });
        match took {
            Ok(true) => {}
            Ok(false) => return 0,
            Err(e) => {
                tracing::warn!(shard = %to.0, from = %from.0, error = %e, "composition hydrator: rows not taken over; will retry");
                return 0;
            }
        }
        store.clear_cache();
        store.set_applied(to, at);
        self.last_applied_cache = at;
        if let Some(m) = &self.metrics {
            m.set_shard_stalled(to, false);
        }
        self.waits_since = None;
        tracing::info!(shard = %to.0, from = %from.0, at = at.0, "composition hydrator: took over the rows of a merged shard");
        1
    }

    /// The cut of a shard that this one comes from brought it further, a halt
    /// for want of a base included.
    fn was_given_rows(&mut self) -> bool {
        let given = self.compositions.applied(self.shard_id);
        let given = given.unwrap_or(self.last_applied_cache);
        let further = given > self.last_applied_cache;
        if further {
            self.last_applied_cache = given;
            self.halted_cache = false;
            if let Some(m) = self.metrics.as_ref().filter(|_| self.waits_since.is_some()) {
                m.set_shard_stalled(self.shard_id, false);
            }
            self.waits_since = None;
        }
        further
    }

    /// The log begins behind a gap. Whether that is a birth, and the rows from
    /// before it are still to come from this node's copy of a shard that this
    /// one comes from (ADR-033 §3a). If this node has none, or has one from
    /// behind the cut, only a base brings them.
    async fn awaits_its_rows(&mut self, log: &(impl LogOps + ?Sized), born: &[Born]) -> bool {
        let here = self.last_applied_cache;
        // Also the cut of a shard that a merged one came from: until this node
        // is past it, that shard has rows here which the merge brought along.
        // The rows of a merged shard itself go with the base.
        let cuts = born.iter().filter(|b| !b.whole);
        for split in cuts.filter(|b| here < b.at) {
            let Ok(there) = self.compositions.applied(split.of) else {
                return true;
            };
            // After that one: the cut sets this one first.
            if self.was_given_rows() {
                return true;
            }
            if there < split.cut && (there.0 > 0 || log.shard_health(split.of).await.is_ok()) {
                self.waits(&format!(
                    "for the rows from shard {}, which is at {} and gives them at {}",
                    split.of.0, there.0, split.cut.0
                ));
                return true;
            }
        }
        false
    }

    /// It cannot go on yet, and `what` says why. After a while that is said
    /// aloud.
    fn waits(&mut self, what: &str) {
        let now = std::time::Instant::now();
        let since = *self.waits_since.get_or_insert(now);
        if now.duration_since(since) < ROWS_WAIT_ALARM {
            return;
        }
        self.waits_since = Some(now);
        if let Some(m) = &self.metrics {
            m.set_shard_stalled(self.shard_id, true);
        }
        tracing::warn!(shard = %self.shard_id.0, "composition hydrator: still waits {what}");
    }

    fn enter_halt_mode(
        &mut self,
        shard_id: ShardId,
        expected_seq: u64,
        first_visible_seq: u64,
    ) -> u64 {
        tracing::error!(
            shard = %shard_id.0,
            last_applied = self.last_applied_cache.0,
            expected_next = expected_seq,
            first_visible = first_visible_seq,
            "composition hydrator: gap detected — log compaction outran us; entering halt mode",
        );
        // Persist halt flag so subsequent restarts also short-circuit.
        let batch = HydrationBatch {
            shard_id,
            puts: Vec::new(),
            removes: Vec::new(),
            owned: Vec::new(),
            name_ops: Vec::new(),
            namespaces: Vec::new(),
            new_last_applied_seq: self.last_applied_cache,
            stuck_state: None,
            halted: Some(true),
            migrated_chunk_evictions: Vec::new(),
            gone: JudgedBy::default(),
            as_files: Vec::new(),
        };
        // #374 item 2: halted only once the flag is durable. If the write
        // fails the hydrator stays un-halted in memory; the gap is still
        // there, so the next poll applies nothing and retries the write.
        if let Err(e) = self
            .compositions
            .with_storage_locked(|s| s.apply_hydration_batch(batch))
        {
            tracing::error!(
                shard = %shard_id.0,
                error = %e,
                "composition hydrator: could not persist halt mode; will retry next poll",
            );
        } else {
            self.halted_cache = true;
        }
        if let Some(ref m) = self.metrics {
            m.set_shard_stalled(shard_id, true);
        }
        0
    }
}

// ---------------------------------------------------------------------------
// Per-op staging functions: decode the delta payload, push the result into
// the appropriate batch vec, and return the outcome.
// ---------------------------------------------------------------------------

/// A decoded Create delta, its name already sealed.
struct CreateRow {
    id: CompositionId,
    namespace_id: NamespaceId,
    /// The namespace's owner and shard, if it is known here.
    namespace: Option<(kiseki_common::ids::OrgId, ShardId)>,
    size: u64,
    name: Option<SealedName>,
    content_type: Option<crate::naming::SealedAttribute>,
    chunk_plaintext_lens: Option<Vec<u32>>,
    perspective_seq: Option<PerspectiveSeq>,
    node: Node,
    condition: NameCondition,
}

/// What a [`NamedChange`] changes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    /// The name: it gets another one, or it goes and the object with it.
    Name {
        /// See [`RightsNote::over`].
        over: Option<CompositionId>,
    },
    /// Who may do what, if the list is still the one that `replaces` set.
    Rights { replaces: Option<uuid::Uuid> },
}

/// Whose row stays in a removal: see [`RightsNote::stays`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stays {
    WhatHasTheName,
    ThisObject,
}

/// A decoded [`NamedChange`], its names already sealed.
struct ChangeRow {
    what: Change,
    /// The file's new list, or in a rename the one for a file that has none.
    rights: Option<SealedRights>,
    judged_by: JudgedBy,
    at_ms: u64,
    stays: Option<Stays>,
    id: uuid::Uuid,
    ns: NamespaceId,
    file: CompositionId,
    name: SealedName,
    to: Option<SealedName>,
}

/// Idempotent: if the comp is already visible (durable or in-batch
/// from a previous create in the same poll), nothing to do — but
/// still re-bind the name so a follower that re-applies a Create
/// delta after a name index has been wiped converges. The
/// perspective-seq guard at apply time (MF-1) keeps a stale-seq
/// re-bind from regressing a newer-seq winner.
fn stage_again(
    store: &CompositionStore,
    staging: &mut Staging,
    (ns, name, id, file): (
        NamespaceId,
        Option<SealedName>,
        CompositionId,
        CompositionId,
    ),
    written: (Option<PerspectiveSeq>, u64),
) -> DeltaOutcome {
    if let Some(name) = name {
        // ADR-047 hot-path timer (hydrator.bind_name) — re-bind
        // path. Cheaper than the fresh-create bind but
        // fires on every replayed Create on a follower.
        let bound = kiseki_tracing::hot_span!("hydrator.bind_name", {
            staging.bind_name(store, ns, name, id, file, written)
        });
        if let Err(e) = bound {
            return lookup_failed(&e);
        }
    }
    staging.owned.insert(id);
    DeltaOutcome::Applied
}

fn stage_create(
    store: &CompositionStore,
    staging: &mut Staging,
    delta: &kiseki_log::delta::Delta,
    row: CreateRow,
) -> DeltaOutcome {
    let CreateRow {
        id: comp_id,
        namespace_id,
        namespace,
        size,
        name,
        content_type,
        chunk_plaintext_lens,
        perspective_seq,
        node,
        condition,
    } = row;
    let (there, over) = match staging.view(store, comp_id) {
        Ok(row) => {
            let over = row.as_ref().is_some_and(|r| r.node.replaced_by.is_some());
            (row.is_some(), over)
        }
        Err(e) => return lookup_failed(&e),
    };
    match staging.applied_before(store, comp_id, there, condition) {
        Ok(true) => return DeltaOutcome::Applied,
        Ok(false) => {}
        Err(e) => return lookup_failed(&e),
    }
    if over {
        // The same Create again does not bring back what was replaced since.
        staging.owned.insert(comp_id);
        return DeltaOutcome::Applied;
    }
    let at_ms = node.at_ms;
    staging.emptied = None;
    let judged_by = node.judged_by.clone();
    let judged = staging.judge(store, namespace_id, name, node, condition);
    let judged = judged.and_then(|judged| match judged {
        Ok((name, mut node)) => {
            node.at_ms = at_ms;
            node.judged_by.and(&judged_by);
            staging.keep_what_is_there(store, namespace_id, comp_id, name, node, condition)
        }
        Err(outcome) => Ok(Err(outcome)),
    });
    let (name, mut node) = match judged {
        Ok(Ok((name, node))) => (name, node),
        // The gateway that logged it finds the outcome.
        Ok(Err(outcome)) => {
            staging.outcomes.push((Judged::Change(comp_id.0), outcome));
            return DeltaOutcome::Applied;
        }
        Err(e) => return lookup_failed(&e),
    };
    // Each object starts a file. That of one that was there before is still its own: what goes on
    // with it or takes its name replaces the object.
    let file = comp_id;
    if there {
        let again = (namespace_id, name, comp_id, file);
        return stage_again(store, staging, again, (perspective_seq, at_ms));
    }
    // Without the namespace, skip and retry: the producer side either
    // hasn't emitted the NamespaceCreate yet (rolling upgrade), or there's
    // a delta-ordering bug. Past the retry budget the hydrator alarms as
    // stalled and keeps retrying (I-CP6, G35c).
    let Some((tenant_id_for_comp, shard_id_for_comp)) = namespace else {
        return DeltaOutcome::TransientSkip {
            reason: "namespace_not_registered",
        };
    };
    if let Some(name) = name {
        let (object, written) = ((comp_id, file), (perspective_seq, at_ms));
        let bound = bind_new(
            store,
            staging,
            (namespace_id, name),
            object,
            written,
            &mut node,
        );
        if let Err(e) = bound {
            return lookup_failed(&e);
        }
    }
    if condition != NameCondition::Any {
        staging
            .outcomes
            .push((Judged::Change(comp_id.0), Outcome::Made));
    }
    let chunks = delta.header.chunk_refs.clone();
    let has_inline_data = delta.header.has_inline_data
        || (chunks.is_empty() && size > 0 && size <= INLINE_DATA_THRESHOLD);
    staging.put(Composition {
        id: comp_id,
        tenant_id: tenant_id_for_comp,
        namespace_id,
        shard_id: shard_id_for_comp,
        chunks,
        version: 1,
        size,
        has_inline_data,
        content_type,
        // Per-chunk plaintext lens ride along in the create-delta
        // payload when the producer carried them (currently only
        // S3 multipart `complete_multipart`, where parts have
        // arbitrary plaintext sizes). Regular PUTs leave the slot
        // `None` and the read path uses MAX_PLAINTEXT_PER_CHUNK
        // index math.
        chunk_plaintext_lens: chunk_plaintext_lens.unwrap_or_default(),
        // ADR-048 §"ChunkRef extends": fresh creates start with all
        // chunks implicit Hot in the pool the write landed in. The
        // slab-EC compactor flips entries to Cold via
        // `MigrateChunkLocations` after a slab is durable.
        chunk_locations: Vec::new(),
        node,
        hashed_key: delta.header.hashed_key,
        refs_in: None,
    });
    DeltaOutcome::Applied
}

fn stage_update(
    store: &CompositionStore,
    staging: &mut Staging,
    delta: &kiseki_log::delta::Delta,
) -> DeltaOutcome {
    let Some((comp_id, size)) = decode_composition_update_payload(&delta.payload.ciphertext) else {
        return DeltaOutcome::PermanentSkip {
            reason: "update_payload_decode",
        };
    };
    let chunks = delta.header.chunk_refs.clone();
    match staging.is_elsewhere(store, comp_id) {
        Ok(false) => {}
        Ok(true) => return ELSEWHERE,
        Err(e) => return lookup_failed(&e),
    }
    let row = match staging.view(store, comp_id) {
        Ok(row) => row,
        Err(e) => return lookup_failed(&e),
    };
    let Some(mut comp) = row else {
        // Either no prior Create on this node, or a prior Delete in
        // the same batch killed it. Transient: a future poll with the
        // Create's delta replicated will let this Update go through.
        return DeltaOutcome::TransientSkip {
            reason: "update_before_create",
        };
    };
    // Idempotent: state already matches → no-op (don't double-bump
    // version on re-applied deltas).
    if comp.chunks == chunks && comp.size == size {
        return DeltaOutcome::Applied;
    }
    comp.chunks = chunks;
    comp.size = size;
    comp.version += 1;
    comp.has_inline_data = delta.header.has_inline_data
        || (comp.chunks.is_empty() && comp.size > 0 && comp.size <= INLINE_DATA_THRESHOLD);
    staging.put(comp);
    DeltaOutcome::Applied
}

fn stage_delete(
    store: &CompositionStore,
    staging: &mut Staging,
    delta: &kiseki_log::delta::Delta,
) -> DeltaOutcome {
    let Some(comp_id) = decode_composition_delete_payload(&delta.payload.ciphertext) else {
        return DeltaOutcome::PermanentSkip {
            reason: "delete_payload_decode",
        };
    };
    // Also drops the object's name, in delta order: without that, a
    // GET-by-key after the delete would resolve to a composition that is
    // gone. Deletes come from the synchronous path only (ADR-014) and carry
    // no `PerspectiveSeq`; Raft order decides.
    let entry = Judged::Entry(staging.shard, delta.header.sequence);
    let row = staging.view(store, comp_id);
    let outcome = match row.and_then(|row| Ok((row, staging.is_elsewhere(store, comp_id)?))) {
        Ok((Some(_), true)) => Outcome::Elsewhere,
        Ok((Some(row), false)) => {
            staging.remove_by(store, entry, &row);
            Outcome::Made
        }
        Ok((None, _)) => Outcome::Refused,
        Err(e) => return lookup_failed(&e),
    };
    staging.outcomes.push((entry, outcome));
    DeltaOutcome::Applied
}

fn lookup_failed(e: &PersistentStoreError) -> DeltaOutcome {
    tracing::warn!(error = %e, "composition hydrator: cannot read the store; will retry");
    DeltaOutcome::TransientSkip {
        reason: "store_read",
    }
}

/// Rename or remove a file, in delta order, while it has the name that the
/// client saw. Of two clients that rename it, only one does.
fn stage_change(
    store: &CompositionStore,
    staging: &mut Staging,
    change: ChangeRow,
) -> DeltaOutcome {
    let id = change.id;
    match try_change(store, staging, change) {
        Ok(outcome) => {
            staging.outcomes.push((Judged::Change(id), outcome));
            DeltaOutcome::Applied
        }
        Err(e) => lookup_failed(&e),
    }
}

/// Gives a new object its name. If a later write has that already, it ended this object.
fn bind_new(
    store: &CompositionStore,
    staging: &mut Staging,
    (ns, name): (NamespaceId, SealedName),
    (id, file): (CompositionId, CompositionId),
    written: (Option<PerspectiveSeq>, u64),
    node: &mut crate::node::Node,
) -> Result<(), PersistentStoreError> {
    // ADR-047 hot-path timer (hydrator.bind_name) — fresh-create
    // path. Same label as the re-bind site in `stage_again` so the
    // histogram aggregates both replay and fresh costs (the
    // per-name-replication index hot path #127 closed).
    let later = kiseki_tracing::hot_span!("hydrator.bind_name", {
        staging.bind_name(store, ns, name, id, file, written)
    })?;
    if let Some(by) = later {
        let row = staging.view(store, by)?;
        node.end(by, row.map_or(0, |row| row.node.at_ms));
    }
    Ok(())
}

/// The object is over, whatever its name is, and its row stays.
fn end_object(
    store: &CompositionStore,
    staging: &mut Staging,
    (ns, object): (NamespaceId, CompositionId),
    at_ms: u64,
) -> Result<Outcome, PersistentStoreError> {
    let row = staging.view(store, object)?;
    let Some(row) = row.filter(|row| row.namespace_id == ns && row.node.is_file()) else {
        return Ok(Outcome::Refused);
    };
    if staging.is_elsewhere(store, object)? {
        return Ok(Outcome::Elsewhere);
    }
    staging.end_by_itself(row, at_ms);
    Ok(Outcome::Made)
}

/// What becomes of the change. Nothing is staged if it is not made.
fn try_change(
    store: &CompositionStore,
    staging: &mut Staging,
    change: ChangeRow,
) -> Result<Outcome, PersistentStoreError> {
    let ChangeRow {
        what,
        rights,
        judged_by,
        at_ms,
        stays,
        id,
        ns,
        file,
        name,
        to,
    } = change;
    if stays == Some(Stays::ThisObject) {
        return end_object(store, staging, (ns, file), at_ms);
    }
    let Some(object) = staging.has_name(store, ns, &name.token, file)? else {
        return Ok(Outcome::Refused);
    };
    if staging.is_elsewhere(store, object)? {
        return Ok(Outcome::Elsewhere);
    }
    if let Change::Rights { replaces } = what {
        let Some(mut row) = staging.view(store, object)? else {
            return Ok(Outcome::Refused);
        };
        let set_by = row.node.rights.as_ref().map(SealedRights::set_by);
        if set_by == Some(id) {
            return Ok(Outcome::Made);
        }
        if set_by != replaces {
            return Ok(Outcome::Outdated);
        }
        row.node.rights = rights;
        row.node.judged_by.and(&judged_by);
        staging.put(row);
        return Ok(Outcome::Made);
    }
    let Some(to) = to else {
        // A flush may have been first in the log: then this removes what that
        // stored, and not the object that the sender saw.
        if let Some(row) = staging.view(store, object)? {
            if row.node.is_directory() {
                staging.gone.and(&judged_by);
                staging.gone.and(&row.node.judged_by);
            }
            if stays.is_some() && row.node.is_file() {
                staging.end_by_itself(row, at_ms);
            } else {
                staging.remove_by(store, Judged::Change(id), &row);
            }
        }
        return Ok(Outcome::Made);
    };
    // Its gateway did not know of the cut: the two are in different shards now.
    if staging.gave_away(store, &to.token.0)? {
        return Ok(Outcome::Elsewhere);
    }
    let Some(mut moved) = staging.view(store, object)? else {
        return Ok(Outcome::Refused);
    };
    let there = staging.name_now(store, ns, &to.token)?;
    if let Change::Name { over: Some(over) } = what {
        if there.as_ref().map(|(_, file)| *file) != Some(over) {
            return Ok(Outcome::Outdated);
        }
    }
    let replaced = match there {
        Some((id, _)) if id != object => staging.view(store, id)?,
        _ => None,
    };
    if let Some(gone) = replaced {
        // RFC 8881 §18.26.3: a directory and a file do not replace each other.
        // The gateway looked before, but one may have been made since.
        if gone.node.is_directory() != moved.node.is_directory() {
            return Ok(Outcome::Refused);
        }
        // A directory or a symlink exists only by its name.
        if !gone.node.is_file() {
            staging.gone.and(&gone.node.judged_by);
            staging.remove(gone.id);
        }
    }
    // At its old name it shut people out, too.
    if moved.node.is_directory() {
        staging.gone.and(&judged_by);
        staging.gone.and(&moved.node.judged_by);
    }
    // The store drops the name the object had, and its file goes along.
    staging.bind_name(store, ns, to, object, object, (None, at_ms))?;
    staging.as_files.insert(ns);
    if rights.is_some() || !judged_by.positions().is_empty() {
        moved.node.rights = moved.node.rights.or(rights);
        moved.node.judged_by.and(&judged_by);
        staging.put(moved);
    }
    Ok(Outcome::Made)
}

/// ADR-048 — apply a `MigrateChunkLocations` delta. Flips the
/// composition's `chunk_locations[idx]` entries to
/// `ChunkRefLocation::Cold { pool_name, slab_id, offset_in_slab,
/// length }` for every entry in the payload, and stages the migrated
/// chunk IDs for hot-tier eviction (I-SE4) — the commit hook walks
/// `migrated_chunk_evictions` and decrements the local chunk store's
/// refcount.
///
/// Operates against the staged-or-durable view so an in-batch Create
/// followed by a migration applies correctly. An unknown composition
/// or an out-of-range chunk index degrades to `PermanentSkip` — the
/// compactor only emits this op against compositions it observed in
/// the store, but defense-in-depth on the apply side keeps the state
/// machine deterministic if a malformed delta ever lands.
fn stage_migrate_chunk_locations(
    store: &CompositionStore,
    staging: &mut Staging,
    delta: &kiseki_log::delta::Delta,
) -> DeltaOutcome {
    let Some(decoded) =
        crate::composition::decode_migrate_chunk_locations_payload(&delta.payload.ciphertext)
    else {
        return DeltaOutcome::PermanentSkip {
            reason: "migrate_chunk_locations_payload_decode",
        };
    };
    // Apply against the staged-or-durable view; the same composition
    // can appear in an earlier Create + this Migrate in one batch.
    match staging.is_elsewhere(store, decoded.composition_id) {
        Ok(false) => {}
        // The compactor finds it again, in the shard it is in.
        Ok(true) => return ELSEWHERE,
        Err(e) => return lookup_failed(&e),
    }
    let row = match staging.view(store, decoded.composition_id) {
        Ok(row) => row,
        Err(e) => return lookup_failed(&e),
    };
    let Some(mut comp) = row else {
        return DeltaOutcome::PermanentSkip {
            reason: "migrate_chunk_locations_unknown_composition",
        };
    };
    // Promote `chunk_locations` to a same-length-as-chunks vec on
    // first migration. The default empty vec is the
    // "everything-Hot-in-the-creation-pool" sentinel; once we record
    // even one Cold entry we must carry a full per-chunk vec so the
    // read path can branch correctly.
    if comp.chunk_locations.len() != comp.chunks.len() {
        let default_pool = comp
            .chunk_locations
            .iter()
            .map(|loc| match loc {
                kiseki_common::ChunkRefLocation::Hot { pool_name }
                | kiseki_common::ChunkRefLocation::Cold { pool_name, .. } => pool_name.clone(),
            })
            .next()
            .unwrap_or_default();
        comp.chunk_locations = vec![
            kiseki_common::ChunkRefLocation::Hot {
                pool_name: default_pool,
            };
            comp.chunks.len()
        ];
    }
    for (chunk_idx, offset_in_slab, length) in &decoded.entries {
        let idx = *chunk_idx as usize;
        if idx >= comp.chunk_locations.len() {
            tracing::warn!(
                comp_id = %comp.id.0,
                chunk_idx = idx,
                len = comp.chunk_locations.len(),
                "migrate_chunk_locations: chunk_idx out of range",
            );
            continue;
        }
        let cold = kiseki_common::ChunkRefLocation::Cold {
            pool_name: decoded.pool_name.clone(),
            slab_id: decoded.slab_id,
            offset_in_slab: *offset_in_slab,
            length: *length,
        };
        let was = std::mem::replace(&mut comp.chunk_locations[idx], cold);
        // I-C2: one that was cold already gave up its hot copy. The compactor
        // logs a move again if it had no answer, and moves it to other slabs.
        if matches!(was, kiseki_common::ChunkRefLocation::Hot { .. }) {
            if let Some(chunk_id) = comp.chunks.get(idx).map(|r| r.chunk_id) {
                staging.migrated_chunk_evictions.push(chunk_id);
            }
        }
    }
    staging.puts.insert(comp.id, comp);
    DeltaOutcome::Applied
}

/// ADR-040 Phase 18 — register a namespace on this follower.
fn stage_namespace_create(staging: &mut Staging, delta: &kiseki_log::delta::Delta) -> DeltaOutcome {
    let Some(ns) = crate::composition::decode_namespace_create_payload(&delta.payload.ciphertext)
    else {
        return DeltaOutcome::PermanentSkip {
            reason: "namespace_create_payload_decode",
        };
    };
    staging.namespace_inserts.push(ns);
    DeltaOutcome::Applied
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::naming::testing::{key, source};
    use crate::naming::NameKey as _;

    /// The Content-Type of `id`, opened.
    fn content_type(store: &CompositionStore, id: CompositionId) -> Option<String> {
        opened(&store.get(id).unwrap())
    }

    /// The Content-Type of `comp`, opened.
    fn opened(comp: &Composition) -> Option<String> {
        use crate::naming::NameKey as _;
        let sealed = comp.content_type.as_ref()?;
        Some(key().open_attribute(comp.id, sealed).unwrap())
    }
    use crate::composition::{
        encode_composition_create_payload, encode_composition_delete_payload,
        encode_composition_update_payload, CompositionOps, CompositionStore,
    };

    /// Test helper: encode a nameless Create payload (no name, no
    /// per-chunk lens, no perspective-seq). Mirrors the shape the
    /// internal hydrator-test path needs without forcing every
    /// call site to repeat `None, &[], None`.
    fn enc_create(comp_id: CompositionId, ns_id: NamespaceId, bytes_written: u64) -> Vec<u8> {
        encode_composition_create_payload(comp_id, ns_id, bytes_written, None, &[], None)
    }
    use crate::namespace::Namespace;
    use kiseki_common::ids::{
        ChunkId, ChunkRef, CompositionId, NamespaceId, NodeId, OrgId, ShardId,
    };
    use kiseki_log::delta::OperationType;
    use kiseki_log::shard::ShardConfig;
    use kiseki_log::traits::{AppendDeltaRequest, LogOps};
    use kiseki_log::MemShardStore;

    fn fresh_store_with_default_ns() -> Arc<CompositionStore> {
        let store = CompositionStore::new();
        add_default_ns(&store);
        Arc::new(store)
    }

    fn add_default_ns(store: &CompositionStore) {
        let bootstrap_tenant = OrgId(uuid::Uuid::from_u128(1));
        let bootstrap_ns = NamespaceId(uuid::Uuid::from_u128(2));
        let bootstrap_shard = ShardId(uuid::Uuid::from_u128(1));
        store.add_namespace(Namespace {
            id: bootstrap_ns,
            tenant_id: bootstrap_tenant,
            shard_id: bootstrap_shard,
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),
            size_band_pools: crate::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });
    }

    fn now_timestamp() -> kiseki_common::time::DeltaTimestamp {
        kiseki_common::time::DeltaTimestamp {
            hlc: kiseki_common::time::HybridLogicalClock {
                physical_ms: 0,
                logical: 0,
                node_id: NodeId(0),
            },
            wall: kiseki_common::time::WallTime {
                millis_since_epoch: 0,
                timezone: "UTC".into(),
            },
            quality: kiseki_common::time::ClockQuality::Ntp,
        }
    }

    fn fresh_log() -> (MemShardStore, ShardId) {
        let log = MemShardStore::new();
        let shard_id = ShardId(uuid::Uuid::from_u128(1));
        let tenant = OrgId(uuid::Uuid::from_u128(1));
        log.create_shard(shard_id, tenant, NodeId(1), ShardConfig::default());
        (log, shard_id)
    }

    async fn append_delta_op(
        log: &MemShardStore,
        shard_id: ShardId,
        op: OperationType,
        payload: Vec<u8>,
        chunk_refs: Vec<ChunkRef>,
    ) {
        log.append_delta(AppendDeltaRequest {
            shard_id,
            tenant_id: OrgId(uuid::Uuid::from_u128(1)),
            operation: op,
            timestamp: now_timestamp(),
            hashed_key: [0u8; 32],
            chunk_refs,
            payload,
            has_inline_data: false,
        })
        .await
        .unwrap();
    }

    async fn append_create(
        log: &MemShardStore,
        shard_id: ShardId,
        payload: Vec<u8>,
        chunk_refs: Vec<ChunkRef>,
    ) {
        append_delta_op(log, shard_id, OperationType::Create, payload, chunk_refs).await;
    }

    /// F-1 RED pin (2026-05-15 GCP perf-run observation): the hydrator
    /// catches up at ~50 deltas/sec when fed a burst, observed as a
    /// 100 k-delta backlog accumulating in the seconds after a fio
    /// write phase. Symptom downstream: every subsequent
    /// protocol-agnostic write blocks waiting on Raft commit ack
    /// because the leader's mutex stack is saturated.
    ///
    /// The hydrator reads up to `KISEKI_HYDRATOR_BATCH` deltas per
    /// poll (default 4 000 post-#231; 1 000 hard-coded at the time of
    /// the observation) and — post-#212 drain-while-busy — re-polls
    /// immediately while applying. The observed 50 ops/sec put the
    /// actual catch-up rate orders of magnitude below the algorithmic
    /// ceiling, which is more than a slow fsync can explain on its
    /// own.
    ///
    /// This test pins a bounded catch-up budget: 5 000 deltas in a
    /// burst must drain in < 5 seconds of wall clock on the same
    /// (in-memory) backend. Today the in-memory backend has no fsync
    /// cost so this test bounds the **algorithmic** ceiling — if it
    /// fails RED, the hydrator's per-delta cost is the bottleneck
    /// (not fjall fsync). If it passes locally, the GCP backlog is
    /// fjall/disk-bound and the bottleneck is in storage.
    #[tokio::test]
    async fn hydrator_drains_5k_delta_burst_within_5s() {
        const N: u64 = 5_000;

        let store = fresh_store_with_default_ns();
        let (log, shard_id) = fresh_log();
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));

        for i in 0..N {
            let comp_id = CompositionId(uuid::Uuid::from_u128(u128::from(i) + 1));
            let payload = enc_create(comp_id, ns_id, 64);
            append_create(
                &log,
                shard_id,
                payload,
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0u8; 32],
                ))],
            )
            .await;
        }

        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard_id).with_name_keys(source());
        let started = std::time::Instant::now();
        let mut applied_total: u64 = 0;
        let deadline = started + std::time::Duration::from_secs(5);
        while applied_total < N && std::time::Instant::now() < deadline {
            applied_total += hydrator.poll(&log).await;
        }
        let elapsed = started.elapsed();
        assert!(
            applied_total >= N,
            "F-1: hydrator only applied {applied_total}/{N} deltas in {:.2}s — \
             the per-delta apply path is slower than the algorithmic ceiling. \
             At 5 000 deltas the in-memory backend (zero fsync, zero disk I/O) \
             should drain in well under a second. If this test stays red, \
             investigate (a) hot loops in `stage_create`, (b) lock-contention on \
             `CompositionStore::storage`, (c) per-delta tracing overhead, before \
             attributing the GCP-observed 50 ops/sec to fjall fsync.",
            elapsed.as_secs_f64(),
        );
    }

    /// #212 (#133 residue): the registry's poll loop must drain a
    /// multi-window backlog in one busy streak, sleeping only once
    /// caught up. Pre-#212 it slept the full interval between every
    /// 1000-delta window, so with the 4 s interval forced here a
    /// 3-window burst needed ≥ 8 s of sleeps; drain-while-busy
    /// finishes in pure apply time (the in-memory SLA test above
    /// budgets 5 s for 5 000 deltas).
    #[tokio::test]
    async fn registry_drains_multi_window_burst_without_interval_sleeps() {
        const N: u64 = 3_000; // 3 poll windows of 1 000
        let store = fresh_store_with_default_ns();
        let (log, shard_id) = fresh_log();
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        for i in 0..N {
            let comp_id = CompositionId(uuid::Uuid::from_u128(u128::from(i) + 1));
            let payload = enc_create(comp_id, ns_id, 64);
            append_create(
                &log,
                shard_id,
                payload,
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0u8; 32],
                ))],
            )
            .await;
        }
        // Builder seams, NOT env vars (env mutation races sibling test
        // threads under plain `cargo test` — the Coverage llvm-cov
        // lane). Window pinned to 1 000: the post-#231 default of
        // 4 000 would fit the whole burst into one window and stop
        // exercising the multi-window drain this test pins.
        let registry = crate::hydrator_registry::HydratorRegistry::new(
            Arc::clone(&store),
            Arc::new(log),
            None,
        )
        .with_name_keys(source())
        .with_poll_interval(std::time::Duration::from_secs(4))
        .with_batch_window(1_000);
        let started = std::time::Instant::now();
        registry.register(shard_id);
        let deadline = started + std::time::Duration::from_secs(6);
        loop {
            let applied = store
                .with_storage_locked(|s| s.last_applied_seq(shard_id))
                .unwrap_or(SequenceNumber(0));
            if applied.0 >= N {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "registry drained only {}/{N} deltas in {:.2}s — the poll loop \
                 is sleeping the interval mid-backlog instead of draining \
                 while busy (#212)",
                applied.0,
                started.elapsed().as_secs_f64(),
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// A read that waits for this node (I-V2, I-V3) does not pay the idle
    /// poll interval, here 4 s: it wakes the hydrator.
    #[tokio::test]
    async fn a_waiting_read_wakes_an_idle_hydrator() {
        let store = fresh_store_with_default_ns();
        let (log, shard_id) = fresh_log();
        let log = Arc::new(log);
        let registry = crate::hydrator_registry::HydratorRegistry::new(
            Arc::clone(&store),
            Arc::clone(&log) as _,
            None,
        )
        .with_name_keys(source())
        .with_poll_interval(std::time::Duration::from_secs(4));
        registry.register(shard_id);
        // Its first poll finds nothing, and it goes idle.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let started = std::time::Instant::now();
        let read = {
            let store = Arc::clone(&store);
            tokio::spawn(async move {
                let deadline = started + std::time::Duration::from_secs(3);
                let applied = || {
                    store
                        .with_storage_locked(|s| s.last_applied_seq(shard_id))
                        .is_ok_and(|s| s.0 >= 1)
                };
                store.hydration().wait_until(deadline, applied).await
            })
        };
        // The entry arrives after the wake, as a committer's round does.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let comp_id = CompositionId(uuid::Uuid::from_u128(1));
        append_create(&log, shard_id, enc_create(comp_id, ns_id, 64), vec![]).await;

        assert!(read.await.unwrap(), "the read met its floor");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "the read waited out the poll interval: {:?}",
            started.elapsed()
        );
    }

    /// #231 — `KISEKI_HYDRATOR_BATCH` parsing: default, explicit
    /// value, clamp floor (0 → 1), clamp ceiling (huge →
    /// `MAX_HYDRATOR_BATCH`), and garbage → default.
    #[test]
    fn hydrator_batch_env_knob_parses_and_clamps() {
        std::env::remove_var("KISEKI_HYDRATOR_BATCH");
        assert_eq!(read_hydrator_batch(), DEFAULT_HYDRATOR_BATCH);

        std::env::set_var("KISEKI_HYDRATOR_BATCH", "250");
        assert_eq!(read_hydrator_batch(), 250);

        std::env::set_var("KISEKI_HYDRATOR_BATCH", "0");
        assert_eq!(read_hydrator_batch(), 1, "0 must clamp to 1, not stall");

        std::env::set_var("KISEKI_HYDRATOR_BATCH", "999999999");
        assert_eq!(
            read_hydrator_batch(),
            MAX_HYDRATOR_BATCH,
            "cap bounds the single-commit latency",
        );

        std::env::set_var("KISEKI_HYDRATOR_BATCH", "not-a-number");
        assert_eq!(read_hydrator_batch(), DEFAULT_HYDRATOR_BATCH);

        std::env::remove_var("KISEKI_HYDRATOR_BATCH");
    }

    /// #231 — drain-accumulation correctness: a backlog deeper than
    /// one window drains in window-sized ATOMIC batches. After every
    /// poll the durable `last_applied_seq` has advanced exactly with
    /// the batch that committed (never mid-batch), and the
    /// #87 gap-evidence/halt logic stays untriggered throughout.
    #[tokio::test]
    async fn hydrator_drains_backlog_in_window_sized_atomic_batches() {
        const N: u64 = 5_000;
        const WINDOW: u64 = 2_000;

        let store = fresh_store_with_default_ns();
        let (log, shard_id) = fresh_log();
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        for i in 0..N {
            let comp_id = CompositionId(uuid::Uuid::from_u128(u128::from(i) + 1));
            let payload = enc_create(comp_id, ns_id, 64);
            append_create(
                &log,
                shard_id,
                payload,
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0u8; 32],
                ))],
            )
            .await;
        }

        // with_batch_window, NOT std::env::set_var: env mutation races
        // sibling test threads under plain `cargo test` (the Coverage
        // llvm-cov lane), which is exactly how this test failed there.
        let mut hydrator = CompositionHydrator::new(Arc::clone(&store), shard_id)
            .with_name_keys(source())
            .with_batch_window(WINDOW);

        for (expected, batch) in [(2_000u64, 2_000u64), (4_000, 2_000), (5_000, 1_000)] {
            let applied = hydrator.poll(&log).await;
            assert_eq!(
                applied, batch,
                "each poll must apply exactly one window (or the tail)",
            );
            // Durable last_applied advanced atomically WITH the batch.
            let durable = store
                .with_storage_locked(|s| s.last_applied_seq(shard_id))
                .unwrap();
            assert_eq!(durable.0, expected);
            assert_eq!(hydrator.last_applied().0, expected);
            assert!(!hydrator.halted(), "windowed drain must never trip halt");
        }
        // Fully drained; a further poll is a no-op.
        assert_eq!(hydrator.poll(&log).await, 0);
        assert_eq!(store.count().unwrap(), N);
    }

    /// #231 STEP-0/STEP-2 probe — the PRODUCTION poll path end-to-end
    /// (`read_deltas` → stage → one atomic fjall commit + fsync per
    /// poll) on REAL disk, swept across `KISEKI_HYDRATOR_BATCH`
    /// window sizes. 1000 = the pre-#231 hard-coded window (before),
    /// 4000 = the new default (after).
    ///
    /// Run: `cargo test -p kiseki-composition --release \
    ///       measure_hydrator_drain_vs_window -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "perf probe: hydrator drain rate vs KISEKI_HYDRATOR_BATCH (real-disk fjall)"]
    #[allow(clippy::cast_precision_loss)]
    async fn measure_hydrator_drain_vs_window() {
        const N: u64 = 10_000;

        let probe_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/probe-231-hydrator");
        let _ = std::fs::remove_dir_all(&probe_root);

        println!();
        println!(
            "{:>7} {:>7} {:>10} {:>12} {:>12}",
            "window", "polls", "wall ms", "per-delta µs", "deltas/s"
        );
        for &window in &[100u64, 500, 1000, 2000, 4000, 5000] {
            std::env::set_var("KISEKI_HYDRATOR_BATCH", window.to_string());

            let dir = probe_root.join(format!("w{window}"));
            std::fs::create_dir_all(&dir).unwrap();
            let storage = crate::persistent::FjallStorage::open(&dir).unwrap();
            let store = Arc::new(CompositionStore::with_storage(Box::new(storage)));
            store.add_namespace(crate::namespace::Namespace {
                id: NamespaceId(uuid::Uuid::from_u128(2)),
                tenant_id: OrgId(uuid::Uuid::from_u128(1)),
                shard_id: ShardId(uuid::Uuid::from_u128(1)),
                read_only: false,
                versioning_enabled: false,
                compliance_tags: Vec::new(),
                tier_policy: Vec::new(),
                size_band_pools: crate::namespace::NamespaceSizeBandPools::default(),
                read_staleness_pref_ms: None,
            });
            let (log, shard_id) = fresh_log();
            let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
            // Modern-shape Create deltas: S3-style name + perspective-seq
            // (the post-P4 ingress emission — the hydrator IS the
            // durable materialization path for these).
            for i in 0..N {
                let comp_id = CompositionId(uuid::Uuid::from_u128(u128::from(i) + 1));
                let name = format!("bench/run-2026-06-10/objects/obj-{i:08}");
                let seq = PerspectiveSeq(kiseki_common::time::HybridLogicalClock {
                    physical_ms: 1_700_000_000_000 + i,
                    logical: 0,
                    node_id: NodeId(3),
                });
                let payload = encode_composition_create_payload(
                    comp_id,
                    ns_id,
                    65_536,
                    Some(&name),
                    &[],
                    Some(seq),
                );
                append_create(
                    &log,
                    shard_id,
                    payload,
                    vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                        [7u8; 32],
                    ))],
                )
                .await;
            }

            let mut hydrator =
                CompositionHydrator::new(Arc::clone(&store), shard_id).with_name_keys(source());
            std::env::remove_var("KISEKI_HYDRATOR_BATCH");
            let started = std::time::Instant::now();
            let mut polls = 0u64;
            let mut applied_total = 0u64;
            while applied_total < N {
                applied_total += hydrator.poll(&log).await;
                polls += 1;
                assert!(polls < N, "stuck: {applied_total}/{N} after {polls} polls");
            }
            let wall = started.elapsed();
            println!(
                "{:>7} {:>7} {:>10.1} {:>12.2} {:>12.0}",
                window,
                polls,
                wall.as_secs_f64() * 1e3,
                wall.as_secs_f64() * 1e6 / N as f64,
                N as f64 / wall.as_secs_f64(),
            );
        }
    }

    /// Build a `CompositionStore` over an arbitrary backend, with the
    /// probe's bootstrap namespace already registered. `stage_create`
    /// `TransientSkip`s when the namespace is missing, so this has to
    /// run before the first poll or every arm measures a skip loop.
    fn probe_store(
        storage: Box<dyn crate::persistent::CompositionStorage>,
    ) -> Arc<CompositionStore> {
        let store = CompositionStore::with_storage(storage);
        store.add_namespace(Namespace {
            id: NamespaceId(uuid::Uuid::from_u128(2)),
            tenant_id: OrgId(uuid::Uuid::from_u128(1)),
            shard_id: ShardId(uuid::Uuid::from_u128(1)),
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),
            size_band_pools: crate::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });
        Arc::new(store)
    }

    /// Drain a hydrator to completion over `log`, returning wall time.
    /// Only the drain is timed — delta construction happens before the
    /// clock starts so the two arms are compared on materialisation
    /// cost alone.
    async fn drain_and_time(
        store: &Arc<CompositionStore>,
        log: &MemShardStore,
        shard_id: ShardId,
        n: u64,
    ) -> std::time::Duration {
        let mut hydrator =
            CompositionHydrator::new(Arc::clone(store), shard_id).with_name_keys(source());
        let started = std::time::Instant::now();
        let mut applied = 0u64;
        let mut polls = 0u64;
        while applied < n {
            applied += hydrator.poll(log).await;
            polls += 1;
            assert!(polls < n + 16, "stuck: {applied}/{n} after {polls} polls");
        }
        started.elapsed()
    }

    /// **Boot-rebuild gate (2026-12-14).** What does it cost to rebuild
    /// the composition index from deltas with no durable store behind
    /// it?
    ///
    /// The target shape is three mechanisms instead of six: Raft log +
    /// snapshot (authoritative, durable), an in-memory composition
    /// index (derived, rebuilt at boot), and the node-local chunk map.
    /// Deleting the composition store's *durability* is what retires
    /// the hydrator convoy — the leader-side watermark round
    /// (`raft_shard_store.rs:1485-1555`), `report_consumer_position`,
    /// halt-on-gap and the stuck-state retries all exist only because
    /// a durable index can lag the log. If the index is rebuilt rather
    /// than persisted, `prune_deltas_below_gc_boundary` cannot outrun
    /// it and there is no lag to bound.
    ///
    /// The one cost that buys is **boot time**: the index must be
    /// rebuilt from snapshot + log tail on every start instead of read
    /// back from fjall. This probe measures that rebuild against the
    /// durable path it would replace.
    ///
    /// - Arm A — `FjallStorage`: today's durable materialisation (F3).
    /// - Arm B — `MemoryStorage`: the proposed in-memory rebuild.
    ///
    /// Read `B/A`: below 1.0 means the rebuild is cheaper than the
    /// durable write it replaces, so boot pays less per delta than
    /// steady state does. The decision input is **per-delta µs in arm
    /// B** — multiply by the realistic post-prune delta count to get
    /// the added boot time.
    ///
    /// **Ratios and scaling shape are the result; absolute
    /// milliseconds are not** — same caveat as probe 4
    /// (`kiseki-raft/tests/fsync_isolation.rs`). Asserts no bound.
    #[tokio::test]
    #[ignore = "slow: perf instrument — boot-rebuild cost vs the durable write it replaces. \
                Prints the pair; asserts no bound."]
    async fn measure_boot_rebuild_vs_durable_materialisation() {
        let probe_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/probe-boot-rebuild");
        let _ = std::fs::remove_dir_all(&probe_root);

        println!();
        println!("boot-rebuild cost: in-memory index vs durable fjall materialisation");
        println!("arm A = FjallStorage (today, F3)   arm B = MemoryStorage (rebuild)");
        println!();
        println!(
            "{:>8} {:>11} {:>11} {:>9} {:>14} {:>13}",
            "deltas", "A wall ms", "B wall ms", "B/A", "B per-delta µs", "B deltas/s",
        );

        for &n in &[1_000u64, 5_000, 10_000, 25_000] {
            // One log per size, shared by both arms: each hydrator
            // tracks its own position, so both replay from seq 1.
            let (log, shard_id) = fresh_log();
            let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
            for i in 0..n {
                let comp_id = CompositionId(uuid::Uuid::from_u128(u128::from(i) + 1));
                let name = format!("bench/boot-rebuild/obj-{i:08}");
                let seq = PerspectiveSeq(kiseki_common::time::HybridLogicalClock {
                    physical_ms: 1_700_000_000_000 + i,
                    logical: 0,
                    node_id: NodeId(3),
                });
                let payload = encode_composition_create_payload(
                    comp_id,
                    ns_id,
                    65_536,
                    Some(&name),
                    &[],
                    Some(seq),
                );
                append_create(
                    &log,
                    shard_id,
                    payload,
                    vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                        [7u8; 32],
                    ))],
                )
                .await;
            }

            let dir = probe_root.join(format!("n{n}"));
            std::fs::create_dir_all(&dir).unwrap();
            let fjall_store = probe_store(Box::new(
                crate::persistent::FjallStorage::open(&dir).unwrap(),
            ));
            let a = drain_and_time(&fjall_store, &log, shard_id, n).await;

            let mem_store = probe_store(Box::new(crate::persistent::MemoryStorage::default()));
            let b = drain_and_time(&mem_store, &log, shard_id, n).await;

            // Both arms must have materialised the same thing, or the
            // comparison is between a drain and a skip loop.
            assert_eq!(fjall_store.count().unwrap(), n, "arm A materialised {n}");
            assert_eq!(mem_store.count().unwrap(), n, "arm B materialised {n}");

            // Lossless: probe sizes are far below 2^32, and a bare
            // `n as f64` trips `clippy::cast_precision_loss` for a
            // non-const `u64` (the older probe escapes it only because
            // its `N` is a `const`).
            let n_f = f64::from(u32::try_from(n).expect("probe sizes fit in u32"));
            println!(
                "{:>8} {:>11.1} {:>11.1} {:>9.2} {:>14.2} {:>13.0}",
                n,
                a.as_secs_f64() * 1e3,
                b.as_secs_f64() * 1e3,
                b.as_secs_f64() / a.as_secs_f64(),
                b.as_secs_f64() * 1e6 / n_f,
                n_f / b.as_secs_f64(),
            );
        }
    }

    #[tokio::test]
    async fn hydrator_installs_composition_from_create_delta() {
        let store = fresh_store_with_default_ns();
        let (log, shard_id) = fresh_log();

        let comp_id = CompositionId(uuid::Uuid::new_v4());
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let chunk_id = ChunkId([7u8; 32]);
        let payload = enc_create(comp_id, ns_id, 1024);
        append_create(
            &log,
            shard_id,
            payload,
            vec![kiseki_common::ids::ChunkRef::without_secret(chunk_id)],
        )
        .await;

        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard_id).with_name_keys(source());
        assert_eq!(hydrator.poll(&log).await, 1);

        let s = store.as_ref();
        let got = s.get(comp_id).unwrap();
        assert_eq!(got.namespace_id, ns_id);
        assert_eq!(got.size, 1024);
        assert_eq!(
            got.chunks,
            vec![kiseki_common::ids::ChunkRef::without_secret(chunk_id)]
        );
    }

    #[tokio::test]
    async fn hydrator_is_idempotent_across_repeated_polls() {
        let store = fresh_store_with_default_ns();
        let (log, shard_id) = fresh_log();
        let comp_id = CompositionId(uuid::Uuid::new_v4());
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let payload = enc_create(comp_id, ns_id, 42);
        append_create(&log, shard_id, payload, vec![]).await;

        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard_id).with_name_keys(source());
        assert_eq!(hydrator.poll(&log).await, 1);
        assert_eq!(hydrator.poll(&log).await, 0);
        assert_eq!(hydrator.poll(&log).await, 0);
        assert_eq!(store.count().unwrap(), 1);
    }

    #[tokio::test]
    async fn hydrator_skips_deltas_with_malformed_payload() {
        let store = fresh_store_with_default_ns();
        let (log, shard_id) = fresh_log();
        // Structurally invalid payload for a Create op (shorter than
        // the fixed prefix). The decoder returns None, the hydrator
        // emits a permanent skip and advances past the bad delta so
        // the loop doesn't get stuck.
        append_create(&log, shard_id, vec![0u8; 5], vec![]).await;

        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard_id).with_name_keys(source());
        assert_eq!(hydrator.poll(&log).await, 0);
        assert_eq!(hydrator.last_applied().0, 1);
    }

    #[tokio::test]
    async fn hydrator_applies_update_delta_replaces_chunks_and_size() {
        let store = fresh_store_with_default_ns();
        let (log, shard_id) = fresh_log();
        let comp_id = CompositionId(uuid::Uuid::new_v4());
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));

        // Seed: Create with 1 chunk, size 100.
        let chunk_a = ChunkId([1u8; 32]);
        append_create(
            &log,
            shard_id,
            enc_create(comp_id, ns_id, 100),
            vec![kiseki_common::ids::ChunkRef::without_secret(chunk_a)],
        )
        .await;

        // Update: 2 chunks, size 250.
        let chunk_b = ChunkId([2u8; 32]);
        let chunk_c = ChunkId([3u8; 32]);
        append_delta_op(
            &log,
            shard_id,
            OperationType::Update,
            encode_composition_update_payload(comp_id, 250),
            vec![
                kiseki_common::ids::ChunkRef::without_secret(chunk_b),
                kiseki_common::ids::ChunkRef::without_secret(chunk_c),
            ],
        )
        .await;

        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard_id).with_name_keys(source());
        assert_eq!(hydrator.poll(&log).await, 2);

        let s = store.as_ref();
        let got = s.get(comp_id).unwrap();
        assert_eq!(
            got.chunks,
            vec![
                kiseki_common::ids::ChunkRef::without_secret(chunk_b),
                kiseki_common::ids::ChunkRef::without_secret(chunk_c)
            ]
        );
        assert_eq!(got.size, 250);
        assert_eq!(got.version, 2, "Update should bump version once");
    }

    #[tokio::test]
    async fn hydrator_applies_delete_delta_removes_composition() {
        let store = fresh_store_with_default_ns();
        let (log, shard_id) = fresh_log();
        let comp_id = CompositionId(uuid::Uuid::new_v4());
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));

        append_create(&log, shard_id, enc_create(comp_id, ns_id, 64), vec![]).await;
        append_delta_op(
            &log,
            shard_id,
            OperationType::Delete,
            encode_composition_delete_payload(comp_id),
            vec![],
        )
        .await;

        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard_id).with_name_keys(source());
        assert_eq!(hydrator.poll(&log).await, 2);

        let s = store.as_ref();
        assert!(s.get(comp_id).is_err(), "Delete should remove composition");

        // Phase 17 N-1 closure: a fresh hydrator reads `last_applied_seq`
        // from the durable store, so a restart past this seq doesn't
        // replay previously-applied deltas. The store's
        // `last_applied_seq` is now 2; h2 polls from 3 and finds nothing.
        // (`s` was a shared borrow of the store; the prior `drop(&s)`
        // was a no-op caught by `clippy::dropping_references`.)
        let mut h2 =
            CompositionHydrator::new(Arc::clone(&store), shard_id).with_name_keys(source());
        assert_eq!(h2.poll(&log).await, 0);
    }

    #[tokio::test]
    async fn hydrator_transient_skip_does_not_advance_until_threshold() {
        // I-CP6 as amended 2026-12-15 (G35c): a Create whose namespace
        // isn't registered is a TransientSkip. The hydrator never
        // advances past it: after the retry budget it alarms and keeps
        // retrying. Advancing would lose the acknowledged write once the
        // log is pruned past it. When the dependency arrives, the delta
        // applies.
        std::env::set_var("KISEKI_HYDRATOR_TRANSIENT_RETRIES", "3");

        // Fresh store with NO namespace registered.
        let store = Arc::new(CompositionStore::new());
        let (log, shard_id) = fresh_log();

        let comp_id = CompositionId(uuid::Uuid::new_v4());
        let late_ns = NamespaceId(uuid::Uuid::from_u128(999));
        append_create(&log, shard_id, enc_create(comp_id, late_ns, 100), vec![]).await;

        let metrics = Arc::new(
            crate::metrics::CompositionMetrics::register(&prometheus::Registry::new()).unwrap(),
        );
        let mut hydrator = CompositionHydrator::new(Arc::clone(&store), shard_id)
            .with_name_keys(source())
            .with_metrics(Arc::clone(&metrics));
        // Past the budget (3) and beyond: never advances, keeps counting.
        for expected in 1..=5 {
            assert_eq!(hydrator.poll(&log).await, 0);
            store.with_storage_locked(|s| {
                assert_eq!(
                    s.last_applied_seq(shard_id).unwrap().0,
                    0,
                    "advanced past an un-applied delta after {expected} retries"
                );
                assert_eq!(
                    s.stuck_state(shard_id).unwrap(),
                    Some((SequenceNumber(1), expected))
                );
            });
        }
        assert_eq!(metrics.hydrator_stalled.get(), 1, "no stall alarm");

        // The dependency arrives: the delta applies, the stall clears.
        store.add_namespace(Namespace {
            id: late_ns,
            tenant_id: OrgId(uuid::Uuid::from_u128(1)),
            shard_id,
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),
            size_band_pools: crate::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });
        assert_eq!(hydrator.poll(&log).await, 1);
        store.with_storage_locked(|s| {
            assert_eq!(s.last_applied_seq(shard_id).unwrap().0, 1);
            assert_eq!(s.stuck_state(shard_id).unwrap(), None);
        });
        assert!(store.get(comp_id).is_ok());
        assert_eq!(metrics.hydrator_stalled.get(), 0, "stall alarm not cleared");

        std::env::remove_var("KISEKI_HYDRATOR_TRANSIENT_RETRIES");
    }

    /// Stub `LogOps` that returns a configurable list of deltas + a
    /// configurable `tip`. Lets the hydrator-gap-detection test
    /// trigger §D6.3's halt-mode path without needing a log backend
    /// that supports compaction (the in-process `MemShardStore`
    /// doesn't model log truncation).
    ///
    /// Closes auditor finding A3.
    struct GapInjectingLog {
        deltas: std::sync::Mutex<Vec<Delta>>,
        tip: kiseki_common::ids::SequenceNumber,
        /// Lowest sequence still in the log's view, after any GC.
        /// `SequenceNumber(0)` means "no compaction has occurred" —
        /// fresh shard or all-deltas-still-present states. Issue #87
        /// rule: halt only fires when this is > `last_applied + 1`.
        earliest_visible: kiseki_common::ids::SequenceNumber,
        shard_id: ShardId,
        tenant_id: OrgId,
        born: Vec<Born>,
        /// The logs of other shards here. If there are none, this one answers
        /// for every shard.
        others: Vec<GapInjectingLog>,
        /// The shards whose small objects' bytes may be missing here.
        owed: std::sync::Mutex<HashMap<ShardId, u64>>,
        /// The read pins.
        pins: std::sync::Mutex<Vec<PinEntry>>,
        /// One that comes while the deltas are read.
        pinned_while_read: std::sync::Mutex<Option<PinEntry>>,
        /// The shards whose logs are gone (ADR-034 §2b).
        closed: Vec<ShardId>,
    }

    impl GapInjectingLog {
        fn of(&self, shard: ShardId) -> Result<&Self, kiseki_log::error::LogError> {
            if self.others.is_empty() || self.shard_id == shard {
                return Ok(self);
            }
            let other = self.others.iter().find(|log| log.shard_id == shard);
            other.ok_or(kiseki_log::error::LogError::ShardNotFound(shard))
        }
    }

    use kiseki_log::delta::Delta;
    use kiseki_log::pins::{AskedPin, PinEntry};
    use kiseki_log::shard::{ShardConfig as LogShardConfig, ShardInfo, ShardState};

    // Test-stub for `LogOps`: only the two methods the hydrator
    // actually calls (`read_deltas`, `shard_health`) are real. The
    // rest are `unimplemented!()` because hitting them would mean the
    // hydrator under test took a code path the gap-detection scenarios
    // don't exercise. The `restriction` lint forbids `unimplemented!`
    // in production, but stubbing the trait this way is the cleanest
    // expression of the intent in test code.
    #[allow(clippy::unimplemented)]
    #[async_trait::async_trait]
    impl LogOps for GapInjectingLog {
        fn closed(&self, shard: ShardId) -> Option<kiseki_log::counts::ClosedShard> {
            let closed = self.closed.contains(&shard);
            closed.then(|| kiseki_log::counts::ClosedShard {
                tenant: self.tenant_id,
                gave_to: Vec::new(),
            })
        }
        async fn pins_here(
            &self,
            shard: ShardId,
        ) -> Result<Vec<PinEntry>, kiseki_log::error::LogError> {
            Ok(self.of(shard)?.pins.lock().unwrap().clone())
        }
        async fn append_once(
            &self,
            req: kiseki_log::traits::AppendChunkAndDeltaRequest,
            _seq: kiseki_log::intent::PerspectiveSeq,
            _under: Vec<kiseki_log::leases::LeaseProof>,
        ) -> Result<kiseki_log::traits::Placed, kiseki_log::error::LogError> {
            let at = self.append_chunk_and_delta_with_forwarding(req).await?;
            Ok(kiseki_log::traits::Placed::In(at))
        }

        async fn put_intent_and_fan(
            &self,
            _shard_id: ShardId,
            _intent: kiseki_log::intent::WriteIntent,
        ) -> Result<(), kiseki_log::error::LogError> {
            unimplemented!("test stub: hydrator never produces intents")
        }
        async fn append_chunk_and_delta(
            &self,
            _: kiseki_log::traits::AppendChunkAndDeltaRequest,
        ) -> Result<kiseki_common::ids::SequenceNumber, kiseki_log::error::LogError> {
            unimplemented!("test stub: hydrator never appends")
        }

        async fn append_delta(
            &self,
            _req: AppendDeltaRequest,
        ) -> Result<kiseki_common::ids::SequenceNumber, kiseki_log::error::LogError> {
            unimplemented!("test stub: hydrator never appends")
        }
        async fn read_deltas(
            &self,
            req: ReadDeltasRequest,
        ) -> Result<Vec<Delta>, kiseki_log::error::LogError> {
            let log = self.of(req.shard_id)?;
            let new = log.pinned_while_read.lock().unwrap().take();
            log.pins.lock().unwrap().extend(new);
            let d = log.deltas.lock().unwrap();
            Ok(d.iter()
                .filter(|x| x.header.sequence >= req.from && x.header.sequence <= req.to)
                .cloned()
                .collect())
        }
        async fn shard_health(
            &self,
            shard_id: ShardId,
        ) -> Result<ShardInfo, kiseki_log::error::LogError> {
            let log = self.of(shard_id)?;
            Ok(ShardInfo {
                shard_id: log.shard_id,
                tenant_id: log.tenant_id,
                raft_members: vec![NodeId(1)],
                voters: vec![NodeId(1)],
                leader: Some(NodeId(1)),
                tip: log.tip,
                delta_count: log.deltas.lock().unwrap().len() as u64,
                byte_size: 0,
                state: ShardState::Healthy,
                config: LogShardConfig::default(),
                range_start: [0u8; 32],
                range_end: [0xFFu8; 32],
                born: log.born.clone(),
                children: Vec::new(),
            })
        }
        async fn earliest_visible_seq(
            &self,
            shard_id: ShardId,
        ) -> Result<kiseki_common::ids::SequenceNumber, kiseki_log::error::LogError> {
            Ok(self.of(shard_id)?.earliest_visible)
        }
        fn payloads_owed(&self, shard_id: ShardId) -> Option<u64> {
            self.owed.lock().unwrap().get(&shard_id).copied()
        }
        fn owe_payloads(
            &self,
            shard_id: ShardId,
            upto: SequenceNumber,
        ) -> Result<(), kiseki_log::error::LogError> {
            self.of(shard_id)?;
            self.owed.lock().unwrap().insert(shard_id, upto.0);
            Ok(())
        }
        async fn set_maintenance(
            &self,
            _shard_id: ShardId,
            _enabled: bool,
        ) -> Result<(), kiseki_log::error::LogError> {
            unimplemented!()
        }
        async fn truncate_log(
            &self,
            _shard_id: ShardId,
        ) -> Result<kiseki_common::ids::SequenceNumber, kiseki_log::error::LogError> {
            unimplemented!()
        }
        async fn compact_shard(
            &self,
            _shard_id: ShardId,
        ) -> Result<u64, kiseki_log::error::LogError> {
            unimplemented!()
        }
        fn create_shard(
            &self,
            _shard_id: ShardId,
            _tenant_id: OrgId,
            _node_id: NodeId,
            _config: LogShardConfig,
        ) {
            unimplemented!()
        }
        fn update_shard_range(
            &self,
            _shard_id: ShardId,
            _range_start: [u8; 32],
            _range_end: [u8; 32],
        ) {
            unimplemented!()
        }
        fn set_shard_state(&self, _shard_id: ShardId, _state: ShardState) {
            unimplemented!()
        }
        fn set_shard_config(&self, _shard_id: ShardId, _config: LogShardConfig) {
            unimplemented!()
        }
        async fn register_consumer(
            &self,
            _shard_id: ShardId,
            _consumer: &str,
            _position: kiseki_common::ids::SequenceNumber,
        ) -> Result<(), kiseki_log::error::LogError> {
            unimplemented!()
        }
        async fn advance_watermark(
            &self,
            _shard_id: ShardId,
            _consumer: &str,
            _position: kiseki_common::ids::SequenceNumber,
        ) -> Result<(), kiseki_log::error::LogError> {
            unimplemented!()
        }
    }

    fn build_delta_at_seq(seq: u64, payload: Vec<u8>) -> Delta {
        Delta {
            header: kiseki_log::delta::DeltaHeader {
                sequence: kiseki_common::ids::SequenceNumber(seq),
                shard_id: ShardId(uuid::Uuid::from_u128(1)),
                tenant_id: OrgId(uuid::Uuid::from_u128(1)),
                operation: OperationType::Create,
                timestamp: now_timestamp(),
                hashed_key: [0u8; 32],
                tombstone: false,
                chunk_refs: Vec::new(),
                payload_size: u32::try_from(payload.len()).unwrap_or(u32::MAX),
                has_inline_data: false,
            },
            payload: kiseki_log::delta::DeltaPayload {
                ciphertext: payload,
                auth_tag: Vec::new(),
                nonce: Vec::new(),
                system_epoch: None,
                tenant_epoch: None,
                tenant_wrapped_material: Vec::new(),
            },
        }
    }

    /// ADR-040 §D11: a namespace recorded from the log comes back after a
    /// restart as its latest delta left it, and the hydrator goes on. Boot
    /// asks for this only without a control plane; with one, see #371.
    #[tokio::test]
    async fn a_restart_restores_a_namespace_known_only_from_the_log() {
        let base = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, Into::into);
        let dir = tempfile::tempdir_in(base).unwrap();
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let ns = |read_only| Namespace {
            id: NamespaceId(uuid::Uuid::from_u128(0x371)),
            read_only,
            ..fresh_store_with_default_ns().list_namespaces()[0].clone()
        };
        let ns_delta = |seq, read_only| {
            let mut d = build_delta_at_seq(
                seq,
                crate::composition::encode_namespace_create_payload(&ns(read_only)),
            );
            d.header.operation = OperationType::NamespaceCreate;
            d
        };
        let create = |seq| {
            let id = CompositionId(uuid::Uuid::from_u128(u128::from(seq)));
            build_delta_at_seq(seq, enc_create(id, ns(false).id, 1))
        };
        let open = || {
            Arc::new(CompositionStore::with_storage(Box::new(
                crate::persistent::FjallStorage::open(dir.path()).unwrap(),
            )))
        };
        {
            let store = open();
            let deltas = vec![ns_delta(1, false), create(2), ns_delta(3, true)];
            let mut h =
                CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
            assert_eq!(h.poll(&shard_log(deltas, 1, 3)).await, 3);
        }

        let store = open();
        assert_eq!(store.namespace(ns(true).id), None, "not without asking");
        assert_eq!(store.restore_namespaces().unwrap(), 1);
        assert_eq!(store.namespace(ns(true).id), Some(ns(true)));
        let mut h = CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
        h.poll(&shard_log(vec![create(4)], 1, 4)).await;
        assert_eq!(h.last_applied(), kiseki_common::ids::SequenceNumber(4));
    }

    /// ADR-040 §D6.2: a row this node wrote before its own Create delta was
    /// hydrated (an NFS create, a multipart complete) belongs to that
    /// delta's shard. Left out of the base, the object is missing on every
    /// node that recovers from it, and the delta below the base is gone.
    #[tokio::test]
    async fn a_row_written_before_its_own_create_delta_is_in_the_shard_base() {
        let dir = tempfile::tempdir().unwrap();
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let store = Arc::new(CompositionStore::with_storage(Box::new(
            crate::persistent::FjallStorage::open(dir.path()).unwrap(),
        )));
        let ns = fresh_store_with_default_ns().list_namespaces()[0].clone();
        store.add_namespace(ns.clone());
        let id = |n: u64| CompositionId(uuid::Uuid::from_u128(u128::from(n)));
        for n in [1, 2] {
            store.create_at(id(n), ns.id, Vec::new(), 1).unwrap();
        }
        let mut delete = build_delta_at_seq(3, encode_composition_delete_payload(id(2)));
        delete.header.operation = OperationType::Delete;
        let deltas = vec![
            build_delta_at_seq(1, enc_create(id(1), ns.id, 1)),
            build_delta_at_seq(2, enc_create(id(2), ns.id, 1)),
            delete,
        ];
        let mut h = CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
        assert_eq!(h.poll(&shard_log(deltas, 1, 3)).await, 3);

        let base = store
            .with_storage_locked(|s| s.export_shard_base(shard))
            .unwrap();
        let ids: Vec<_> = base.compositions.iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![id(1)], "the live row, and not the deleted one");
    }

    /// #371, reproduced at unit level. A namespace that reached a follower
    /// only through its `NamespaceCreate` delta is gone after a restart
    /// (ADR-040 §D11 keeps namespaces in memory), while `last_applied`
    /// persisted past that delta. The next `Create` into the namespace is
    /// then a transient skip forever: the hydrator stalls.
    ///
    /// **Pins the defect** so the suite stays green while the fix waits on
    /// D28b (persist namespaces in the hydration batch; drop the lookup
    /// from `stage_create`; or refuse `CreateBucket` when provisioning
    /// fails). The fix makes this test fail: invert it then.
    #[tokio::test]
    async fn a_delta_only_namespace_is_lost_on_restart_and_stalls_the_hydrator_371() {
        let base = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, Into::into);
        let dir = tempfile::tempdir_in(base).unwrap();
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let tenant = OrgId(uuid::Uuid::from_u128(1));
        let ns_fallback = NamespaceId(uuid::Uuid::from_u128(0x371));
        let defaults = fresh_store_with_default_ns().list_namespaces();
        let open = |path: &std::path::Path| {
            let store = CompositionStore::with_storage(Box::new(
                crate::persistent::FjallStorage::open(path).unwrap(),
            ));
            for ns in &defaults {
                store.add_namespace(ns.clone());
            }
            Arc::new(store)
        };

        let mut ns_delta = build_delta_at_seq(
            1,
            crate::composition::encode_namespace_create_payload(&Namespace {
                id: ns_fallback,
                ..defaults[0].clone()
            }),
        );
        ns_delta.header.operation = OperationType::NamespaceCreate;
        let log = |deltas: Vec<Delta>, tip: u64| GapInjectingLog {
            deltas: std::sync::Mutex::new(deltas),
            tip: kiseki_common::ids::SequenceNumber(tip),
            earliest_visible: kiseki_common::ids::SequenceNumber(0),
            shard_id: shard,
            tenant_id: tenant,
            born: Vec::new(),
            others: Vec::new(),
            owed: std::sync::Mutex::default(),
            pins: std::sync::Mutex::default(),
            pinned_while_read: std::sync::Mutex::default(),
            closed: Vec::new(),
        };

        {
            let store = open(dir.path());
            let mut h =
                CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
            let first = vec![
                ns_delta.clone(),
                build_delta_at_seq(
                    2,
                    enc_create(CompositionId(uuid::Uuid::from_u128(21)), ns_fallback, 1),
                ),
            ];
            assert_eq!(
                h.poll(&log(first, 2)).await,
                2,
                "before the restart both apply"
            );
        }

        // Restart: same storage, namespaces rebuilt from the defaults only.
        let store = open(dir.path());
        let mut h = CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
        let after = vec![
            ns_delta,
            build_delta_at_seq(
                2,
                enc_create(CompositionId(uuid::Uuid::from_u128(21)), ns_fallback, 1),
            ),
            build_delta_at_seq(
                3,
                enc_create(CompositionId(uuid::Uuid::from_u128(31)), ns_fallback, 1),
            ),
        ];
        let l = log(after, 3);
        for _ in 0..3 {
            let _ = h.poll(&l).await;
        }
        let last = store.with_storage_locked(|s| s.last_applied_seq(shard).unwrap());
        assert_eq!(
            last.0, 2,
            "#371 pinned: the hydrator must be stuck before seq 3 (if it advanced, #371 is fixed: invert this test)"
        );
        assert!(
            store.namespace(ns_fallback).is_none(),
            "#371 pinned: the namespace was lost"
        );
        let stuck = store.with_storage_locked(|s| s.stuck_state(shard).unwrap());
        assert!(
            matches!(stuck, Some((seq, retries)) if seq.0 == 3 && retries >= 1),
            "#371 pinned: stuck retrying seq 3, got {stuck:?}"
        );
    }

    /// Storage whose durable halt write fails while `fail_halt` is set.
    struct HaltWriteFails {
        inner: crate::persistent::MemoryStorage,
        fail_halt: Arc<std::sync::atomic::AtomicBool>,
        fail_reads: Arc<std::sync::atomic::AtomicBool>,
        /// A write is stored, and then the sync fails.
        fail_sync: Arc<std::sync::atomic::AtomicBool>,
        /// Who asks for the position waits here twice.
        gate: Option<Arc<std::sync::Barrier>>,
    }

    impl HaltWriteFails {
        fn sync(&self) -> Result<(), crate::persistent::PersistentStoreError> {
            if self.fail_sync.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(std::io::Error::other("injected: sync fails").into());
            }
            Ok(())
        }

        fn may_read(&self) -> Result<(), crate::persistent::PersistentStoreError> {
            if self.fail_reads.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(std::io::Error::other("injected: read fails").into());
            }
            Ok(())
        }
    }

    impl crate::persistent::CompositionStorage for HaltWriteFails {
        fn counts(
            &self,
            ns: NamespaceId,
        ) -> Result<crate::persistent::Counts, crate::persistent::PersistentStoreError> {
            self.inner.counts(ns)
        }

        fn count_anew(
            &self,
            rest: &dyn Fn() -> bool,
        ) -> Result<
            Vec<(NamespaceId, crate::persistent::Counts)>,
            crate::persistent::PersistentStoreError,
        > {
            self.inner.count_anew(rest)
        }

        fn freeze(
            &self,
        ) -> Result<Arc<dyn crate::persistent::Frozen>, crate::persistent::PersistentStoreError>
        {
            self.inner.freeze()
        }
        fn may_have_directories(
            &self,
            ns: NamespaceId,
        ) -> Result<bool, crate::persistent::PersistentStoreError> {
            self.inner.may_have_directories(ns)
        }
        fn used_as_files(
            &self,
            ns: NamespaceId,
        ) -> Result<bool, crate::persistent::PersistentStoreError> {
            self.inner.used_as_files(ns)
        }
        fn export_shard_base(
            &self,
            shard_id: kiseki_common::ids::ShardId,
        ) -> Result<crate::persistent::ShardBase, crate::persistent::PersistentStoreError> {
            self.inner.export_shard_base(shard_id)
        }
        fn drop_closed(
            &self,
            shard_id: kiseki_common::ids::ShardId,
        ) -> Result<(), crate::persistent::PersistentStoreError> {
            self.inner.drop_closed(shard_id)?;
            self.sync()
        }
        fn install_shard_base(
            &self,
            base: crate::persistent::ShardBase,
            born: &[Born],
        ) -> Result<(), crate::persistent::PersistentStoreError> {
            self.inner.install_shard_base(base, born)?;
            self.sync()
        }
        fn base_from(
            &self,
            shard_id: ShardId,
        ) -> Result<SequenceNumber, crate::persistent::PersistentStoreError> {
            self.may_read()?;
            self.inner.base_from(shard_id)
        }
        fn given(
            &self,
            shard_id: ShardId,
        ) -> Result<Vec<GivenPart>, crate::persistent::PersistentStoreError> {
            self.may_read()?;
            self.inner.given(shard_id)
        }
        fn owner_of(
            &self,
            id: CompositionId,
        ) -> Result<Option<ShardId>, crate::persistent::PersistentStoreError> {
            self.may_read()?;
            self.inner.owner_of(id)
        }
        fn replaced(
            &self,
            after: Option<CompositionId>,
            at_most: usize,
        ) -> Result<Vec<CompositionId>, crate::persistent::PersistentStoreError> {
            self.inner.replaced(after, at_most)
        }
        fn set_aside(
            &self,
            ids: &[CompositionId],
        ) -> Result<(), crate::persistent::PersistentStoreError> {
            self.inner.set_aside(ids)
        }
        fn aside(
            &self,
            until_ms: u64,
            after: Option<(u64, CompositionId)>,
            at_most: usize,
        ) -> Result<Vec<(u64, CompositionId)>, crate::persistent::PersistentStoreError> {
            self.inner.aside(until_ms, after, at_most)
        }
        fn not_aside(
            &self,
            ended_ms: u64,
            id: CompositionId,
        ) -> Result<(), crate::persistent::PersistentStoreError> {
            self.inner.not_aside(ended_ms, id)
        }
        fn need_base(
            &self,
            shard_id: ShardId,
            from: SequenceNumber,
        ) -> Result<(), crate::persistent::PersistentStoreError> {
            self.inner.need_base(shard_id, from)
        }
        fn give_rows(
            &self,
            part: &GivenPart,
        ) -> Result<(), crate::persistent::PersistentStoreError> {
            self.inner.give_rows(part)?;
            self.sync()
        }
        fn namespaces(&self) -> Result<Vec<Namespace>, crate::persistent::PersistentStoreError> {
            self.inner.namespaces()
        }
        fn get(
            &self,
            id: CompositionId,
        ) -> Result<Option<Composition>, crate::persistent::PersistentStoreError> {
            self.may_read()?;
            self.inner.get(id)
        }
        fn count(&self) -> Result<u64, crate::persistent::PersistentStoreError> {
            self.inner.count()
        }
        fn list_in_namespace(
            &self,
            ns: NamespaceId,
        ) -> Result<Vec<Composition>, crate::persistent::PersistentStoreError> {
            self.inner.list_in_namespace(ns)
        }
        fn put(&self, comp: Composition) -> Result<(), crate::persistent::PersistentStoreError> {
            self.inner.put(comp)
        }
        fn remove(
            &self,
            id: CompositionId,
        ) -> Result<bool, crate::persistent::PersistentStoreError> {
            self.inner.remove(id)
        }
        fn name_check(
            &self,
            ns: NamespaceId,
        ) -> Result<Option<[u8; 32]>, crate::persistent::PersistentStoreError> {
            self.inner.name_check(ns)
        }
        fn name_check_record(
            &self,
            ns: NamespaceId,
            check: [u8; 32],
        ) -> Result<(), crate::persistent::PersistentStoreError> {
            self.inner.name_check_record(ns, check)
        }
        fn name_lookup(
            &self,
            ns: NamespaceId,
            name: &crate::naming::NameToken,
        ) -> Result<Option<CompositionId>, crate::persistent::PersistentStoreError> {
            self.inner.name_lookup(ns, name)
        }
        fn name_for(
            &self,
            id: CompositionId,
        ) -> Result<
            Option<(NamespaceId, crate::naming::SealedName)>,
            crate::persistent::PersistentStoreError,
        > {
            self.inner.name_for(id)
        }
        fn file_lookup(
            &self,
            file: CompositionId,
        ) -> Result<Option<crate::persistent::FileNow>, crate::persistent::PersistentStoreError>
        {
            self.inner.file_lookup(file)
        }
        fn file_named(
            &self,
            ns: NamespaceId,
            name: &crate::naming::NameToken,
        ) -> Result<Option<(CompositionId, CompositionId)>, crate::persistent::PersistentStoreError>
        {
            self.inner.file_named(ns, name)
        }
        fn rows_named(
            &self,
            ns: NamespaceId,
            names: &[crate::naming::NameToken],
            seen: &JudgedBy,
            shards: &[ShardId],
        ) -> Result<crate::persistent::NamedRows, crate::persistent::PersistentStoreError> {
            self.inner.rows_named(ns, names, seen, shards)
        }
        fn rows_wanted(
            &self,
            ns: NamespaceId,
            wanted: &mut dyn FnMut(crate::naming::SealedName) -> bool,
            seen: &JudgedBy,
            shards: &[ShardId],
        ) -> Result<crate::persistent::NamedRows, crate::persistent::PersistentStoreError> {
            self.inner.rows_wanted(ns, wanted, seen, shards)
        }
        fn name_insert(
            &self,
            ns: NamespaceId,
            name: crate::naming::SealedName,
            id: CompositionId,
        ) -> Result<(), crate::persistent::PersistentStoreError> {
            self.inner.name_insert(ns, name, id)
        }
        fn name_seq_lookup(
            &self,
            ns: NamespaceId,
            name: &crate::naming::NameToken,
        ) -> Result<Option<PerspectiveSeq>, crate::persistent::PersistentStoreError> {
            self.inner.name_seq_lookup(ns, name)
        }
        fn name_seq_record(
            &self,
            ns: NamespaceId,
            name: crate::naming::NameToken,
            seq: Option<PerspectiveSeq>,
        ) -> Result<(), crate::persistent::PersistentStoreError> {
            self.inner.name_seq_record(ns, name, seq)
        }
        fn name_remove(
            &self,
            ns: NamespaceId,
            name: &crate::naming::NameToken,
        ) -> Result<bool, crate::persistent::PersistentStoreError> {
            self.inner.name_remove(ns, name)
        }
        fn name_list(
            &self,
            ns: NamespaceId,
        ) -> Result<
            Vec<(crate::naming::SealedName, CompositionId, CompositionId)>,
            crate::persistent::PersistentStoreError,
        > {
            self.inner.name_list(ns)
        }
        fn last_applied_seq(
            &self,
            shard_id: ShardId,
        ) -> Result<kiseki_common::ids::SequenceNumber, crate::persistent::PersistentStoreError>
        {
            self.may_read()?;
            if let Some(gate) = &self.gate {
                gate.wait();
                gate.wait();
            }
            self.inner.last_applied_seq(shard_id)
        }
        fn stuck_state(
            &self,
            shard_id: ShardId,
        ) -> Result<
            Option<(kiseki_common::ids::SequenceNumber, u32)>,
            crate::persistent::PersistentStoreError,
        > {
            self.inner.stuck_state(shard_id)
        }
        fn halted(
            &self,
            shard_id: ShardId,
        ) -> Result<bool, crate::persistent::PersistentStoreError> {
            self.inner.halted(shard_id)
        }
        fn halted_any(&self) -> Result<bool, crate::persistent::PersistentStoreError> {
            self.inner.halted_any()
        }
        fn apply_hydration_batch(
            &self,
            batch: crate::persistent::HydrationBatch,
        ) -> Result<(), crate::persistent::PersistentStoreError> {
            if batch.halted == Some(true)
                && self.fail_halt.load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(std::io::Error::other("injected: halt write fails").into());
            }
            self.inner.apply_hydration_batch(batch)?;
            self.sync()
        }
    }

    /// I-V3, ADR-047 R3-6. The store shows a batch, or a base, before it is
    /// synced and before the hydrator has drained its rows. The position that
    /// a read waits for comes last.
    #[tokio::test]
    async fn a_position_is_given_after_all_that_belongs_to_it() {
        use std::sync::atomic::Ordering::SeqCst;
        let fail_sync = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let store = CompositionStore::with_storage(Box::new(HaltWriteFails {
            inner: crate::persistent::MemoryStorage::new(),
            fail_halt: Arc::default(),
            fail_reads: Arc::default(),
            fail_sync: Arc::clone(&fail_sync),
            gate: None,
        }));
        for ns in fresh_store_with_default_ns().list_namespaces() {
            store.add_namespace(ns);
        }
        let store = Arc::new(store);
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        let id = CompositionId(uuid::Uuid::from_u128(7));
        let upload = store.start_multipart(ns).unwrap();
        store.completion_sent(
            &upload,
            id,
            &crate::log_bridge::any_intent(),
            &RightsNote::default(),
        );
        let seen = |at: u64| {
            let stored = store.with_storage_locked(|s| s.last_applied_seq(shard).unwrap());
            assert_eq!(stored.0, at);
            store.applied(shard).unwrap().0
        };
        let log = shard_log(vec![build_delta_at_seq(1, enc_create(id, ns, 1))], 1, 1);
        let mut h = CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
        assert_eq!(h.poll(&log).await, 0);
        assert_eq!(seen(1), 0);
        assert!(!store.is_completion_logged(id));
        fail_sync.store(false, SeqCst);
        // The one of the server's start does not live on.
        let mut h = CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
        h.poll(&log).await;
        assert_eq!(seen(1), 1);
        assert!(store.is_completion_logged(id));

        let (donor, _) = donor_at_9().await;
        let mut h = h.with_base_fetch(in_process_fetch(donor));
        let log = shard_log(vec![], 10, 9);
        fail_sync.store(true, SeqCst);
        h.halted_cache = true;
        h.poll(&log).await;
        assert_eq!(seen(9), 1);
        fail_sync.store(false, SeqCst);
        h.last_base_pull = None;
        assert!(h.poll(&log).await > 0);
        assert_eq!(seen(9), 9);
    }

    /// Who asks for the position while the first batch begins must not get the
    /// one that this batch stores before it is through.
    #[test]
    fn a_first_batch_waits_for_who_reads_the_position() {
        let gate = Arc::new(std::sync::Barrier::new(2));
        let store = CompositionStore::with_storage(Box::new(HaltWriteFails {
            inner: crate::persistent::MemoryStorage::new(),
            fail_halt: Arc::default(),
            fail_reads: Arc::default(),
            fail_sync: Arc::default(),
            gate: Some(Arc::clone(&gate)),
        }));
        let shard = ShardId(uuid::Uuid::from_u128(1));
        std::thread::scope(|s| {
            let reader = s.spawn(|| store.applied(shard).unwrap());
            gate.wait();
            let batch = s.spawn(|| store.applying(shard, SequenceNumber(0)));
            std::thread::sleep(std::time::Duration::from_millis(100));
            let began = batch.is_finished();
            gate.wait();
            assert!(!began);
            assert_eq!(reader.join().unwrap(), SequenceNumber(0));
        });
    }

    /// @lemma I-V2. A node whose disk fails a read must not pass over an entry
    /// that the other nodes apply, nor take its position for the log's start.
    #[tokio::test]
    async fn a_store_that_cannot_be_read_decides_nothing() {
        let fail_reads = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail = |on| fail_reads.store(on, std::sync::atomic::Ordering::SeqCst);
        let store = CompositionStore::with_storage(Box::new(HaltWriteFails {
            inner: crate::persistent::MemoryStorage::new(),
            fail_halt: Arc::default(),
            fail_reads: Arc::clone(&fail_reads),
            fail_sync: Arc::default(),
            gate: None,
        }));
        for ns in fresh_store_with_default_ns().list_namespaces() {
            store.add_namespace(ns);
        }
        let store = Arc::new(store);
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let id = CompositionId(uuid::Uuid::from_u128(7));
        let mut migrate = build_delta_at_seq(
            2,
            crate::composition::encode_migrate_chunk_locations_payload(
                id,
                "cold",
                kiseki_common::SlabId(uuid::Uuid::from_u128(9)),
                &[],
            ),
        );
        migrate.header.operation = OperationType::MigrateChunkLocations;
        let create = build_delta_at_seq(1, enc_create(id, ns_id, 1));
        let log = shard_log(vec![create, migrate], 1, 2);
        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
        hydrator.batch_window = 1;
        assert_eq!(hydrator.poll(&log).await, 1);

        fail(true);
        assert_eq!(hydrator.poll(&log).await, 0);
        assert_eq!(hydrator.last_applied().0, 1, "passed over an entry");
        let mut restarted =
            CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
        assert_eq!(
            restarted.poll(&log).await,
            0,
            "applied from the start again"
        );

        fail(false);
        assert_eq!(restarted.poll(&log).await, 1);
        assert_eq!(restarted.last_applied().0, 2);
    }

    #[derive(Default)]
    struct Released(std::sync::Mutex<Vec<ChunkId>>);

    impl crate::composition::ChunkEvictionSink for Released {
        fn release_migrated_chunks(&self, chunk_ids: &[ChunkId]) {
            self.0.lock().unwrap().extend(chunk_ids);
        }
    }

    /// I-C2: the compactor logs a move again if it had no answer. The object has
    /// one reference to its hot copy, and gives it up once.
    #[tokio::test]
    async fn a_move_that_is_logged_twice_gives_up_one_reference() {
        let store = fresh_store_with_default_ns();
        let released = Arc::new(Released::default());
        store.set_eviction_sink(Arc::clone(&released) as _);
        let id = CompositionId(uuid::Uuid::from_u128(7));
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        let chunk = ChunkId([5; 32]);
        let mut create = build_delta_at_seq(1, enc_create(id, ns, 4));
        create.header.chunk_refs = vec![ChunkRef::new(chunk, Vec::new())];
        let moved = |seq, slab| {
            let slab = kiseki_common::SlabId(uuid::Uuid::from_u128(slab));
            let entries = [(0, 0, 4)];
            let payload = crate::composition::encode_migrate_chunk_locations_payload(
                id, "cold", slab, &entries,
            );
            let mut moved = build_delta_at_seq(seq, payload);
            moved.header.operation = OperationType::MigrateChunkLocations;
            moved
        };
        let log = shard_log(vec![create, moved(2, 9), moved(3, 9), moved(4, 10)], 1, 4);
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
        assert_eq!(hydrator.poll(&log).await, 4);
        assert_eq!(*released.0.lock().unwrap(), [chunk]);
        let location = &store.get(id).unwrap().chunk_locations[0];
        let slab = kiseki_common::SlabId(uuid::Uuid::from_u128(10));
        assert!(
            matches!(location, kiseki_common::ChunkRefLocation::Cold { slab_id, .. } if *slab_id == slab),
            "{location:?}"
        );
    }

    /// ADR-033 §3a, I-L17: behind a cut the rows of the upper half have to be
    /// another shard's. A hydrator that passed it without moving them would
    /// serve them from the wrong shard for good.
    #[tokio::test]
    async fn a_hydrator_does_not_pass_a_cut_that_it_cannot_read() {
        let store = fresh_store_with_default_ns();
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        let create = |seq, id| {
            let id = CompositionId(uuid::Uuid::from_u128(id));
            build_delta_at_seq(seq, enc_create(id, ns, 1))
        };
        let mut cut = build_delta_at_seq(2, vec![1; 80]);
        cut.header.operation = OperationType::ShardCut;
        let log = shard_log(vec![create(1, 7), cut, create(3, 8)], 1, 3);
        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
        assert_eq!(hydrator.poll(&log).await, 1);
        assert_eq!(hydrator.poll(&log).await, 0);
        assert_eq!(hydrator.last_applied().0, 1);
    }

    /// #374 item 2: a halt that did not reach storage must not be taken
    /// as halted. Before, `enter_halt_mode` discarded the write's result
    /// and set `halted_cache` anyway, so a restart came back un-halted.
    /// Now the next poll sees the gap again and retries the write.
    #[tokio::test]
    async fn a_halt_that_failed_to_persist_is_retried() {
        let fail_halt = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let store = CompositionStore::with_storage(Box::new(HaltWriteFails {
            inner: crate::persistent::MemoryStorage::new(),
            fail_halt: Arc::clone(&fail_halt),
            fail_reads: Arc::default(),
            fail_sync: Arc::default(),
            gate: None,
        }));
        let base = fresh_store_with_default_ns();
        for ns in base.list_namespaces() {
            store.add_namespace(ns);
        }
        let store = Arc::new(store);
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let comp_id = CompositionId(uuid::Uuid::new_v4());
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let log = GapInjectingLog {
            deltas: std::sync::Mutex::new(vec![build_delta_at_seq(
                10,
                enc_create(comp_id, ns_id, 1024),
            )]),
            tip: kiseki_common::ids::SequenceNumber(10),
            earliest_visible: kiseki_common::ids::SequenceNumber(10),
            shard_id: shard,
            tenant_id: OrgId(uuid::Uuid::from_u128(1)),
            born: Vec::new(),
            others: Vec::new(),
            owed: std::sync::Mutex::default(),
            pins: std::sync::Mutex::default(),
            pinned_while_read: std::sync::Mutex::default(),
            closed: Vec::new(),
        };
        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());

        assert_eq!(hydrator.poll(&log).await, 0, "a gap applies nothing");
        assert!(
            !hydrator.halted(),
            "the halt never reached storage: the hydrator must not report halted"
        );
        assert!(!store.with_storage_locked(|s| s.halted(shard).unwrap()));

        fail_halt.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(hydrator.poll(&log).await, 0, "still a gap: nothing applied");
        assert!(hydrator.halted(), "the retried halt is durable");
        assert!(store.with_storage_locked(|s| s.halted(shard).unwrap()));
    }

    /// @lemma I-V2. A gap further on in the log's answer is a gap too: what is
    /// before it is stored, nothing after it, and the next poll halts there.
    #[tokio::test]
    async fn a_gap_inside_the_window_is_not_passed() {
        let store = fresh_store_with_default_ns();
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let id = |n: u64| CompositionId(uuid::Uuid::from_u128(u128::from(n)));
        let at = |n| build_delta_at_seq(n, enc_create(id(n), ns_id, 1));
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let log = shard_log(vec![at(1), at(2), at(4)], 1, 4);
        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
        assert_eq!(hydrator.poll(&log).await, 2);
        assert_eq!(hydrator.last_applied().0, 2);
        assert!(store.get(id(2)).is_ok());
        assert!(store.get(id(4)).is_err(), "applied past a gap");
        assert_eq!(hydrator.poll(&log).await, 0);
        assert!(hydrator.halted());
    }

    #[tokio::test]
    async fn hydrator_halts_when_first_delta_seq_skips_past_expected() {
        // §D6.3 + I-CP5 (A3 closure): after read_deltas, if the first
        // delta's sequence > last_applied + 1, the log compacted past
        // us. Hydrator must enter halt mode.
        let store = fresh_store_with_default_ns();

        // Stub log: the only "visible" delta is at seq=10. The
        // hydrator's last_applied=0, so it polls from seq=1. With no
        // deltas in [1, 9], the first visible delta has seq=10 — gap.
        let comp_id = CompositionId(uuid::Uuid::new_v4());
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let log = GapInjectingLog {
            deltas: std::sync::Mutex::new(vec![build_delta_at_seq(
                10,
                enc_create(comp_id, ns_id, 1024),
            )]),
            tip: kiseki_common::ids::SequenceNumber(10),
            // The visible delta starts at seq=10, so the log has GC'd
            // 1..9. earliest_visible matches what an honest log
            // backend would return — used here just for symmetry; the
            // halt fires off the non-empty-with-skip branch in this
            // scenario, not the empty-with-earliest-visible branch.
            earliest_visible: kiseki_common::ids::SequenceNumber(10),
            shard_id: ShardId(uuid::Uuid::from_u128(1)),
            tenant_id: OrgId(uuid::Uuid::from_u128(1)),
            born: Vec::new(),
            others: Vec::new(),
            owed: std::sync::Mutex::default(),
            pins: std::sync::Mutex::default(),
            pinned_while_read: std::sync::Mutex::default(),
            closed: Vec::new(),
        };

        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), ShardId(uuid::Uuid::from_u128(1)))
                .with_name_keys(source());
        assert!(!hydrator.halted(), "fresh hydrator must not be halted");

        let applied = hydrator.poll(&log).await;
        assert_eq!(applied, 0, "halt mode must not apply anything");
        assert!(hydrator.halted(), "hydrator must enter halt mode");

        // Halt is durable — re-reading the storage's per-shard flag
        // confirms it persisted (I-CP5 / I-CP5b).
        assert!(store.with_storage_locked(|s| s.halted(ShardId(uuid::Uuid::from_u128(1))).unwrap()));
    }

    /// **The constraint that bounds a non-durable composition index.**
    ///
    /// A shard whose delta log has been pruned cannot have its index
    /// rebuilt. `prune_deltas_below_gc_boundary`
    /// (`kiseki-log/src/raft/state_machine.rs:799`) does
    /// `self.deltas.drain(..cut)`, and `snapshot_bytes` serialises
    /// that same `Vec` — so pruned deltas are gone from the snapshot
    /// too. There is nothing left to replay.
    ///
    /// The rebuild halts loudly rather than returning a quietly
    /// partial index, and a halted shard answers 503 on lookup-miss
    /// (I-CP5b) instead of 404. That is the right failure mode, but it
    /// is still a failure: those compositions are unrecoverable.
    ///
    /// This is why the composition store's *durability* is
    /// load-bearing and cannot simply be deleted — it is the record
    /// that survives delta pruning, and it is what licenses pruning in
    /// the first place. An in-memory-only index is safe exactly while
    /// the log remains complete.
    #[tokio::test]
    async fn boot_rebuild_cannot_restore_a_pruned_shard_and_says_so() {
        let shard_id = ShardId(uuid::Uuid::from_u128(1));
        let store = fresh_store_with_default_ns();
        let comp_id = CompositionId(uuid::Uuid::new_v4());
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));

        // A pruned shard: every sequence below 10 has been GC'd.
        let log: Arc<dyn LogOps + Send + Sync> = Arc::new(GapInjectingLog {
            deltas: std::sync::Mutex::new(vec![build_delta_at_seq(
                10,
                enc_create(comp_id, ns_id, 1024),
            )]),
            tip: kiseki_common::ids::SequenceNumber(10),
            earliest_visible: kiseki_common::ids::SequenceNumber(10),
            shard_id,
            tenant_id: OrgId(uuid::Uuid::from_u128(1)),
            born: Vec::new(),
            others: Vec::new(),
            owed: std::sync::Mutex::default(),
            pins: std::sync::Mutex::default(),
            pinned_while_read: std::sync::Mutex::default(),
            closed: Vec::new(),
        });

        let report = crate::hydrator_registry::HydratorRegistry::new(Arc::clone(&store), log, None)
            .with_name_keys(source())
            .rebuild_blocking(&[shard_id])
            .await;

        assert_eq!(
            report.deltas_applied, 0,
            "nothing can be replayed past a prune boundary",
        );
        assert_eq!(
            report.halted,
            vec![shard_id],
            "the rebuild must report the shard halted, not report success",
        );
        assert_eq!(
            store.count().unwrap(),
            0,
            "index is empty, not silently half-filled",
        );
    }

    /// Issue #87 (2026-05-19): the pre-amendment §D6.3 said "empty +
    /// `tip > last_applied` is a gap → halt." That predicate fires
    /// on benign states (snapshot install replaces deltas Vec while
    /// keeping tip, fresh-shard provisioning where sibling shards
    /// have appended deltas, race between `append_delta_inner`'s
    /// `tip++` and `deltas.push`). The corrected rule needs
    /// *positive* evidence that earlier sequences were GC'd —
    /// `earliest_visible_seq > last_applied + 1`. When the log
    /// reports `earliest_visible_seq == 0` (no GC, fresh shard),
    /// the hydrator MUST stay healthy regardless of how high `tip`
    /// has climbed.
    #[tokio::test]
    async fn hydrator_does_not_halt_on_advanced_tip_without_compaction_evidence() {
        let store = fresh_store_with_default_ns();

        let log = GapInjectingLog {
            deltas: std::sync::Mutex::new(Vec::new()), // hydrator's view sees no deltas
            tip: kiseki_common::ids::SequenceNumber(50), // tip says 50
            // Critical: log reports no GC has happened. This is the
            // snapshot-install / fresh-shard / append-race shape that
            // tripped the pre-amendment predicate in production.
            earliest_visible: kiseki_common::ids::SequenceNumber(0),
            shard_id: ShardId(uuid::Uuid::from_u128(1)),
            tenant_id: OrgId(uuid::Uuid::from_u128(1)),
            born: Vec::new(),
            others: Vec::new(),
            owed: std::sync::Mutex::default(),
            pins: std::sync::Mutex::default(),
            pinned_while_read: std::sync::Mutex::default(),
            closed: Vec::new(),
        };

        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), ShardId(uuid::Uuid::from_u128(1)))
                .with_name_keys(source());
        let applied = hydrator.poll(&log).await;
        assert_eq!(applied, 0);
        assert!(
            !hydrator.halted(),
            "empty deltas + advanced tip + no compaction evidence MUST NOT halt (issue #87)",
        );
        assert!(
            !store.with_storage_locked(|s| s.halted(ShardId(uuid::Uuid::from_u128(1))).unwrap()),
            "halt flag MUST NOT have been persisted (issue #87)",
        );
    }

    #[tokio::test]
    async fn hydrator_halts_when_empty_response_and_earliest_visible_past_us() {
        // Genuine compaction-gap signal: read_deltas returns empty
        // AND the log's earliest_visible_seq is already past our
        // expected next — i.e., the log itself reports that the
        // entries we wanted have been GC'd. This is the corrected
        // empty-branch halt condition (ADR-040 §D6.3 amended).
        let store = fresh_store_with_default_ns();

        let log = GapInjectingLog {
            deltas: std::sync::Mutex::new(Vec::new()),
            tip: kiseki_common::ids::SequenceNumber(50),
            // Log says: lowest seq still visible is 30. Hydrator
            // wanted to read from last_applied+1=1. 30 > 1 → gap.
            earliest_visible: kiseki_common::ids::SequenceNumber(30),
            shard_id: ShardId(uuid::Uuid::from_u128(1)),
            tenant_id: OrgId(uuid::Uuid::from_u128(1)),
            born: Vec::new(),
            others: Vec::new(),
            owed: std::sync::Mutex::default(),
            pins: std::sync::Mutex::default(),
            pinned_while_read: std::sync::Mutex::default(),
            closed: Vec::new(),
        };

        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), ShardId(uuid::Uuid::from_u128(1)))
                .with_name_keys(source());
        let applied = hydrator.poll(&log).await;
        assert_eq!(applied, 0);
        assert!(
            hydrator.halted(),
            "empty + earliest_visible past us is genuine compaction-gap, must halt",
        );
    }

    /// Issue #87 PR-2 (I-CP5b): per-shard halt scope. One shard's
    /// hydrator tripping its compaction-gap MUST NOT propagate the
    /// halt state to other shards sharing the same `CompositionStore`
    /// on the same node. Pre-PR-2 the `halted` field was a single
    /// node-global bool; a single per-shard trip 503'd every read on
    /// the node.
    #[tokio::test]
    async fn shard_halt_does_not_propagate_to_other_shards_on_same_store() {
        let store = fresh_store_with_default_ns();
        let shard_a = ShardId(uuid::Uuid::from_u128(1));
        let shard_b = ShardId(uuid::Uuid::from_u128(2));

        // Trip the halt on shard_a via a genuine compaction-gap.
        let log_a = GapInjectingLog {
            deltas: std::sync::Mutex::new(Vec::new()),
            tip: kiseki_common::ids::SequenceNumber(50),
            earliest_visible: kiseki_common::ids::SequenceNumber(30),
            shard_id: shard_a,
            tenant_id: OrgId(uuid::Uuid::from_u128(1)),
            born: Vec::new(),
            others: Vec::new(),
            owed: std::sync::Mutex::default(),
            pins: std::sync::Mutex::default(),
            pinned_while_read: std::sync::Mutex::default(),
            closed: Vec::new(),
        };
        let mut hydrator_a =
            CompositionHydrator::new(Arc::clone(&store), shard_a).with_name_keys(source());
        hydrator_a.poll(&log_a).await;
        assert!(hydrator_a.halted(), "precondition: shard_a halted");
        assert!(
            store.with_storage_locked(|s| s.halted(shard_a).unwrap()),
            "precondition: shard_a halt persisted",
        );

        // The blast radius assertion: shard_b is unrelated to
        // shard_a's failure and MUST NOT inherit the halt flag.
        assert!(
            !store.with_storage_locked(|s| s.halted(shard_b).unwrap()),
            "halt on shard_a MUST NOT propagate to shard_b (I-CP5b, issue #87 PR-2)",
        );

        // And a fresh hydrator for shard_b must observe halted=false
        // at boot.
        let hydrator_b =
            CompositionHydrator::new(Arc::clone(&store), shard_b).with_name_keys(source());
        assert!(
            !hydrator_b.halted(),
            "fresh hydrator on unrelated shard_b MUST boot un-halted (I-CP5b)",
        );
    }

    #[tokio::test]
    async fn hydrator_does_not_halt_when_caught_up_at_tip() {
        // Counter-case: empty response AND tip == last_applied →
        // genuine no-new-deltas. Must NOT halt.
        let store = fresh_store_with_default_ns();
        // Move last_applied to 5 first.
        {
            store
                .with_storage_locked(|s| {
                    s.apply_hydration_batch(HydrationBatch {
                        shard_id: ShardId(uuid::Uuid::from_u128(1)),
                        puts: Vec::new(),
                        removes: Vec::new(),
                        owned: Vec::new(),
                        name_ops: Vec::new(),
                        namespaces: Vec::new(),
                        new_last_applied_seq: kiseki_common::ids::SequenceNumber(5),
                        stuck_state: Some(None),
                        halted: None,
                        migrated_chunk_evictions: Vec::new(),
                        gone: crate::rights::JudgedBy::default(),
                        as_files: Vec::new(),
                    })
                })
                .unwrap();
        }
        let log = GapInjectingLog {
            deltas: std::sync::Mutex::new(Vec::new()),
            tip: kiseki_common::ids::SequenceNumber(5), // we're at tip already
            earliest_visible: kiseki_common::ids::SequenceNumber(0),
            shard_id: ShardId(uuid::Uuid::from_u128(1)),
            tenant_id: OrgId(uuid::Uuid::from_u128(1)),
            born: Vec::new(),
            others: Vec::new(),
            owed: std::sync::Mutex::default(),
            pins: std::sync::Mutex::default(),
            pinned_while_read: std::sync::Mutex::default(),
            closed: Vec::new(),
        };
        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), ShardId(uuid::Uuid::from_u128(1)))
                .with_name_keys(source());
        let applied = hydrator.poll(&log).await;
        assert_eq!(applied, 0);
        assert!(!hydrator.halted(), "caught-up steady state must not halt");
    }

    #[tokio::test]
    async fn hydrator_update_idempotent_when_state_already_matches() {
        // A redundant Update (same chunks + size as the live record)
        // is a no-op — the staging path doesn't bump version when the
        // state already matches. Mirrors `update_at`'s idempotency
        // contract from the in-memory CompositionStore impl.
        let store = fresh_store_with_default_ns();
        let (log, shard_id) = fresh_log();
        let comp_id = CompositionId(uuid::Uuid::new_v4());
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let chunk = ChunkId([9u8; 32]);

        // Create (size=50, no chunks).
        append_create(&log, shard_id, enc_create(comp_id, ns_id, 50), vec![]).await;
        // Update to (size=50, [chunk]) — first update, bumps version to 2.
        append_delta_op(
            &log,
            shard_id,
            OperationType::Update,
            encode_composition_update_payload(comp_id, 50),
            vec![kiseki_common::ids::ChunkRef::without_secret(chunk)],
        )
        .await;
        // Redundant Update (same chunks, same size) — should no-op.
        append_delta_op(
            &log,
            shard_id,
            OperationType::Update,
            encode_composition_update_payload(comp_id, 50),
            vec![kiseki_common::ids::ChunkRef::without_secret(chunk)],
        )
        .await;

        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard_id).with_name_keys(source());
        hydrator.poll(&log).await;
        let v = store.get(comp_id).unwrap().version;
        assert_eq!(v, 2, "version should bump exactly once for two ops");
    }

    /// P4 (#226) — full ingress flow: volatile create at ack, Create
    /// delta in the log, hydrator apply materializes the durable row
    /// AND drains the overlay. The storage-bypass `Staging::view` is
    /// what makes this work (the overlay is invisible to raw storage,
    /// so the skip-on-exists check stages the put).
    #[tokio::test]
    async fn hydrator_apply_materializes_and_drains_volatile_row() {
        let store = fresh_store_with_default_ns();
        let (log, shard_id) = fresh_log();
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let seq = kiseki_log::intent::PerspectiveSeq(kiseki_common::time::HybridLogicalClock {
            physical_ms: 1_700_000_000_000,
            logical: 0,
            node_id: NodeId(7),
        });

        // Ingress-side volatile create (what the gateway's async path
        // does at ack time).
        let comp_id = store
            .create_with_name_volatile(ns_id, "obj", None, vec![], 64, &key())
            .unwrap();
        assert_eq!(store.pending_len(), 1);
        // The hydrator's raw-storage view must NOT see the row (the
        // skip-on-exists bypass that makes durable staging happen).
        assert!(store
            .with_storage_locked(|s| s.get(comp_id).unwrap())
            .is_none());

        // The Create delta the async committer incorporates.
        let payload =
            encode_composition_create_payload(comp_id, ns_id, 64, Some("obj"), &[], Some(seq));
        append_create(&log, shard_id, payload, vec![]).await;

        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard_id).with_name_keys(source());
        assert_eq!(hydrator.poll(&log).await, 1);

        // Durable row materialized through raw storage...
        assert!(
            store
                .with_storage_locked(|s| s.get(comp_id).unwrap())
                .is_some(),
            "hydrator apply must durably materialize the volatile row",
        );
        // ...and the overlay drained.
        assert_eq!(
            store.pending_len(),
            0,
            "apply must drain the pending overlay row",
        );
        // Reads keep resolving (now from storage).
        assert_eq!(store.get(comp_id).unwrap().size, 64);
        // Written when the client was answered, whatever the log says.
        assert_eq!(store.get(comp_id).unwrap().node.at_ms, 1_700_000_000_000);
        assert_eq!(
            store.lookup_by_name(ns_id, "obj", &key()).unwrap(),
            Some(comp_id)
        );
    }

    /// A key deleted and written again must resolve to the new object on a
    /// node that hydrates both deltas in one poll.
    #[tokio::test]
    async fn a_key_deleted_and_rewritten_in_one_poll_keeps_the_new_object() {
        let store = fresh_store_with_default_ns();
        let (log, shard_id) = fresh_log();
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let id = |n: u128| CompositionId(uuid::Uuid::from_u128(n));
        let named = |c| encode_composition_create_payload(c, ns_id, 1, Some("obj"), &[], None);
        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard_id).with_name_keys(source());

        append_create(&log, shard_id, named(id(11)), vec![]).await;
        assert_eq!(hydrator.poll(&log).await, 1);

        let delete = encode_composition_delete_payload(id(11));
        append_delta_op(&log, shard_id, OperationType::Delete, delete, vec![]).await;
        append_create(&log, shard_id, named(id(12)), vec![]).await;
        assert_eq!(hydrator.poll(&log).await, 2);
        assert_eq!(
            store.lookup_by_name(ns_id, "obj", &key()).unwrap(),
            Some(id(12))
        );

        // Written and deleted within one poll: nothing is left behind.
        let delete = encode_composition_delete_payload(id(12));
        append_delta_op(&log, shard_id, OperationType::Delete, delete, vec![]).await;
        append_create(&log, shard_id, named(id(13)), vec![]).await;
        let delete = encode_composition_delete_payload(id(13));
        append_delta_op(&log, shard_id, OperationType::Delete, delete, vec![]).await;
        assert_eq!(hydrator.poll(&log).await, 3);
        assert_eq!(store.lookup_by_name(ns_id, "obj", &key()).unwrap(), None);

        // The delete cleared the first write's sequence, so an older one
        // that lands after it is bound: log order decides.
        let named_at = |c, ms| {
            let seq = PerspectiveSeq(kiseki_common::time::HybridLogicalClock {
                physical_ms: ms,
                logical: 0,
                node_id: NodeId(1),
            });
            encode_composition_create_payload(c, ns_id, 1, Some("obj"), &[], Some(seq))
        };
        append_create(&log, shard_id, named_at(id(14), 10), vec![]).await;
        let delete = encode_composition_delete_payload(id(14));
        append_delta_op(&log, shard_id, OperationType::Delete, delete, vec![]).await;
        append_create(&log, shard_id, named_at(id(15), 5), vec![]).await;
        assert_eq!(hydrator.poll(&log).await, 3);
        assert_eq!(
            store.lookup_by_name(ns_id, "obj", &key()).unwrap(),
            Some(id(15))
        );
    }

    /// A rename of file `f`, or its removal.
    fn enc_change(f: u128, name: &str, to: Option<&str>) -> Vec<u8> {
        enc_change_as(uuid::Uuid::new_v4(), f, name, to)
    }

    fn enc_change_as(id: uuid::Uuid, f: u128, name: &str, to: Option<&str>) -> Vec<u8> {
        let change = NamedChange {
            id,
            namespace_id: NamespaceId(uuid::Uuid::from_u128(2)),
            file: CompositionId(uuid::Uuid::from_u128(f)),
            name: name.into(),
            to: to.map(Into::into),
        };
        crate::encode_named_change(&change, &RightsNote::default()).unwrap()
    }

    /// The name of file `f`, and the object that is its version now.
    fn file_now(store: &CompositionStore, f: u128) -> Option<(String, CompositionId)> {
        let file = CompositionId(uuid::Uuid::from_u128(f));
        let now = store
            .with_storage_locked(|s| s.file_lookup(file))
            .unwrap()?;
        Some((key().open(&now.name).unwrap(), now.object.id))
    }

    fn enc_node(c: CompositionId, name: &str, kind: crate::node::NodeKind<String>) -> Vec<u8> {
        let node = crate::node::NodeCreate {
            kind,
            condition: NameCondition::Absent,
            ..Default::default()
        };
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        crate::encode_node_create_payload(c, ns, name, &node, &RightsNote::default()).unwrap()
    }

    fn enc_file(c: CompositionId, name: &str, condition: NameCondition) -> Vec<u8> {
        let node = crate::node::NodeCreate {
            condition,
            ..Default::default()
        };
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        crate::encode_node_create_payload(c, ns, name, &node, &RightsNote::default()).unwrap()
    }

    /// The next version of a file, made from that object of it.
    fn continues(file: u128, from: u128) -> NameCondition {
        let [file, from] = [file, from].map(|n| CompositionId(uuid::Uuid::from_u128(n)));
        NameCondition::Continues { file, from }
    }

    /// What can have happened to the name `n` before.
    fn changes_of_a_name(ns_id: NamespaceId) -> Vec<(OperationType, Vec<u8>)> {
        use crate::node::NodeKind;
        let id = |n: u128| CompositionId(uuid::Uuid::from_u128(n));
        let seq = |ms: u64| {
            PerspectiveSeq(kiseki_common::time::HybridLogicalClock {
                physical_ms: ms,
                logical: 0,
                node_id: NodeId(1),
            })
        };
        let create = |c, n: &str, s| {
            let payload = encode_composition_create_payload(id(c), ns_id, 1, Some(n), &[], s);
            (OperationType::Create, payload)
        };
        let rename =
            |f, from: &str, to: &str| (OperationType::Rename, enc_change(f, from, Some(to)));
        let delete = |c| {
            (
                OperationType::Delete,
                encode_composition_delete_payload(id(c)),
            )
        };
        vec![
            create(10, "n", None),
            create(11, "n", Some(seq(5))),
            create(12, "n", Some(seq(9))),
            create(13, "other", None),
            rename(13, "other", "n"),
            rename(10, "n", "away"),
            rename(12, "n", "away"),
            rename(13, "n", "other"),
            delete(10),
            delete(12),
            // Again after a newer one: refused, and 13 keeps its name.
            create(13, "n", Some(seq(1))),
            (
                OperationType::Create,
                enc_node(id(14), "n", NodeKind::Directory),
            ),
            (OperationType::Delete, enc_change(14, "n", None)),
            (OperationType::Delete, enc_change(13, "n", None)),
        ]
    }

    /// Who has a name when the log reaches a conditional Create does not
    /// depend on how the replica cut the log into batches. Every sequence of
    /// three changes of one name before it, in one batch and one by one.
    #[tokio::test]
    async fn every_replica_judges_a_conditional_create_alike() {
        use crate::node::NodeKind;
        let dir = tempfile::tempdir().unwrap();
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let id = |n: u128| CompositionId(uuid::Uuid::from_u128(n));
        let kinds = changes_of_a_name(ns_id);
        let (mut made, mut refused, mut replaced) = (0, 0, 0);
        for case in 0..kinds.len().pow(3) {
            let k = kinds.len();
            let ops = [case % k, case / k % k, case / k / k].map(|i| &kinds[i]);
            let mut outcomes = Vec::new();
            // The store that a server has is slower: every 199th sequence.
            let mut replicas = vec![(false, false), (true, false)];
            if case % 199 == 0 {
                replicas.push((false, true));
            }
            for (one_by_one, on_disk) in replicas {
                let store = if on_disk {
                    let storage =
                        crate::persistent::FjallStorage::open(&dir.path().join(case.to_string()));
                    let store = CompositionStore::with_storage(Box::new(storage.unwrap()));
                    add_default_ns(&store);
                    Arc::new(store)
                } else {
                    fresh_store_with_default_ns()
                };
                let (log, shard) = fresh_log();
                let mut hydrator =
                    CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
                for (op, payload) in ops {
                    append_delta_op(&log, shard, *op, payload.clone(), vec![]).await;
                    if one_by_one {
                        hydrator.poll(&log).await;
                    }
                }
                let taken = store.lookup_by_name(ns_id, "n", &key()).unwrap();
                // A PUT that is to replace one object, whichever has the name.
                let on_1 = enc_file(id(96), "n", NameCondition::Is(id(10)));
                append_create(&log, shard, on_1, vec![]).await;
                if one_by_one {
                    hydrator.poll(&log).await;
                    let made = store.get(id(96)).is_ok();
                    assert_eq!(made, taken == Some(id(10)), "{case}");
                    replaced += usize::from(made);
                }
                let taken = taken.map(|had| if had == id(10) { id(96) } else { had });
                append_create(
                    &log,
                    shard,
                    enc_node(id(99), "n", NodeKind::Directory),
                    vec![],
                )
                .await;
                hydrator.poll(&log).await;
                let now = store.lookup_by_name(ns_id, "n", &key()).unwrap();
                let row = store.get(id(99)).ok().map(|r| r.node.is_directory());
                // Two flushes of a file that began as 13, in whatever it is now.
                let files = || -> Vec<_> { (10..=14).map(|f| file_now(&store, f)).collect() };
                let before = files();
                let first = before[3]
                    .as_ref()
                    .map_or(13, |(_, object)| object.0.as_u128());
                for (c, from) in [(98, first), (97, 98)] {
                    let flush = enc_file(id(c), "stale", continues(13, from));
                    append_create(&log, shard, flush, vec![]).await;
                    if one_by_one {
                        hydrator.poll(&log).await;
                    }
                }
                hydrator.poll(&log).await;
                let after = files();
                let flushed = (store.get(id(98)).is_ok(), store.get(id(97)).is_ok());
                if one_by_one {
                    let named = before[3].clone().map(|(name, _)| name);
                    assert_eq!(flushed, (false, named.is_some()), "{case}");
                    assert_eq!(after[3], named.map(|name| (name, id(97))), "{case}");
                    for f in [0, 1, 2, 4] {
                        assert_eq!(after[f], before[f], "{case}: file {f}");
                    }
                    let bound = store.lookup_by_name(ns_id, "stale", &key()).unwrap();
                    assert_eq!(bound, None, "{case}");
                }
                if one_by_one {
                    let (name, there) = match taken {
                        Some(id) => (Some(id), None),
                        None => (Some(id(99)), Some(true)),
                    };
                    assert_eq!((now, row), (name, there), "{case}");
                    made += usize::from(taken.is_none());
                    refused += usize::from(taken.is_some());
                }
                outcomes.push((now, row, flushed, before, after));
            }
            assert!(outcomes.iter().all(|o| *o == outcomes[0]), "{case}");
        }
        let counts = (made, refused, replaced);
        assert!(made > 50 && refused > 50 && replaced > 50, "{counts:?}");
    }

    /// Who removes `d` does not remove what is called `e` by then.
    #[tokio::test]
    async fn a_removal_by_name_is_of_what_has_the_name() {
        use crate::node::NodeKind;
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let id = |n: u128| CompositionId(uuid::Uuid::from_u128(n));
        for one_by_one in [false, true] {
            let store = fresh_store_with_default_ns();
            let (log, shard) = fresh_log();
            let mut hydrator =
                CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
            let deltas = [
                (
                    OperationType::Create,
                    enc_node(id(1), "d", NodeKind::Directory),
                ),
                (
                    OperationType::Create,
                    enc_node(id(2), "gone", NodeKind::Directory),
                ),
                (OperationType::Rename, enc_change(1, "d", Some("e"))),
                (
                    OperationType::Create,
                    enc_node(id(3), "d", NodeKind::Directory),
                ),
                (OperationType::Delete, enc_change(1, "d", None)),
                (OperationType::Delete, enc_change(2, "gone", None)),
            ];
            for (op, payload) in deltas {
                append_delta_op(&log, shard, op, payload, vec![]).await;
                if one_by_one {
                    hydrator.poll(&log).await;
                }
            }
            hydrator.poll(&log).await;
            let there: Vec<_> = (1..=3).map(|c| store.get(id(c)).is_ok()).collect();
            assert_eq!(there, [true, false, true]);
            let at = |n: &str| store.lookup_by_name(ns_id, n, &key()).unwrap();
            assert_eq!((at("d"), at("e")), (Some(id(3)), Some(id(1))));
        }
    }

    /// A flush gives the file its data under the name it has by then, and it
    /// keeps what its CREATE said. The empty object goes, one with data stays.
    #[tokio::test]
    async fn a_flush_follows_its_file() {
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let id = |n: u128| CompositionId(uuid::Uuid::from_u128(n));
        let store = fresh_store_with_default_ns();
        let (log, shard) = fresh_log();
        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
        let empty = crate::node::NodeCreate {
            condition: NameCondition::Absent,
            verifier: Some([7; 8]),
            ..Default::default()
        };
        let empty =
            crate::encode_node_create_payload(id(1), ns_id, "a", &empty, &RightsNote::default())
                .unwrap();
        append_create(&log, shard, empty, vec![]).await;
        let rename = enc_change(1, "a", Some("b"));
        append_delta_op(&log, shard, OperationType::Rename, rename, vec![]).await;
        let flush = |new, size, (file, from)| {
            let node = crate::node::NodeCreate {
                condition: continues(file, from),
                ..Default::default()
            };
            let rights = RightsNote::default();
            crate::composition::encode_flush_payload(id(new), ns_id, "a", size, &node, &rights)
                .unwrap()
        };
        // 2 is the file's version and no file; 9 never was. 5 was made from a
        // version that 3 replaced. The last one is applied again: it does not
        // come back over what followed it.
        for payload in [
            flush(2, 5, (1, 1)),
            flush(3, 6, (1, 2)),
            flush(4, 7, (2, 3)),
            flush(4, 7, (9, 3)),
            flush(5, 7, (1, 2)),
            flush(2, 5, (1, 1)),
        ] {
            append_create(&log, shard, payload, vec![]).await;
        }
        hydrator.poll(&log).await;
        let at = |n: &str| store.lookup_by_name(ns_id, n, &key()).unwrap();
        assert_eq!((at("a"), at("b")), (None, Some(id(3))));
        let there: Vec<_> = (1..=5).map(|c| store.get(id(c)).is_ok()).collect();
        assert_eq!(there, [false, true, true, false, false]);
        let row = store.get(id(3)).unwrap();
        assert_eq!((row.size, row.node.verifier), (6, Some([7; 8])));
        assert_eq!(file_now(&store, 1), Some(("b".into(), id(3))));
        let made = [2, 3, 4, 5].map(|n| store.hydration().outcome(Judged::Change(id(n).0)));
        assert_eq!(
            made,
            [
                Some(Outcome::Made),
                Some(Outcome::Made),
                Some(Outcome::Refused),
                Some(Outcome::Outdated)
            ]
        );
    }

    /// Two clients claim a file by renaming it. Both saw it under its first
    /// name; one gets it.
    #[tokio::test]
    async fn only_one_rename_of_a_name_moves_the_file() {
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let id = |n: u128| CompositionId(uuid::Uuid::from_u128(n));
        for one_by_one in [false, true] {
            let store = fresh_store_with_default_ns();
            let (log, shard) = fresh_log();
            let mut hydrator =
                CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
            let job = encode_composition_create_payload(id(1), ns_id, 1, Some("job"), &[], None);
            append_create(&log, shard, job, vec![]).await;
            let change = |n: u128| uuid::Uuid::from_u128(100 + n);
            // The first one again, as its client had no answer.
            for (n, to) in [(1, "a"), (2, "b"), (3, "a"), (1, "a")] {
                let rename = enc_change_as(change(n), 1, "job", Some(to));
                append_delta_op(&log, shard, OperationType::Rename, rename, vec![]).await;
                if one_by_one {
                    hydrator.poll(&log).await;
                }
            }
            hydrator.poll(&log).await;
            assert_eq!(file_now(&store, 1), Some(("a".into(), id(1))));
            let made = |n| store.hydration().outcome(Judged::Change(change(n)));
            let expected = [
                None,
                Some(Outcome::Made),
                Some(Outcome::Refused),
                Some(Outcome::Refused),
            ];
            assert_eq!([0, 1, 2, 3].map(made), expected);
        }
    }

    /// A multipart completion whose answer was lost is sent again under the
    /// same id, after others wrote to its file and renamed it. It was before them
    /// (ADR-047 R3-6), so the file stays as they left it, and nothing gets the old name.
    #[tokio::test]
    async fn a_repeated_completion_changes_nothing_after_it() {
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let id = |n: u128| CompositionId(uuid::Uuid::from_u128(n));
        let seq = |physical_ms| {
            PerspectiveSeq(kiseki_common::time::HybridLogicalClock {
                physical_ms,
                logical: 0,
                node_id: NodeId(1),
            })
        };
        let complete =
            |s| encode_composition_create_payload(id(1), ns_id, 9, Some("n"), &[], Some(seq(s)));
        for one_by_one in [false, true] {
            let store = fresh_store_with_default_ns();
            let (log, shard) = fresh_log();
            let mut hydrator =
                CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
            for (op, payload) in [
                (OperationType::Create, complete(5)),
                (OperationType::Create, enc_file(id(2), "", continues(1, 1))),
                (OperationType::Rename, enc_change(1, "n", Some("m"))),
                (OperationType::Create, complete(8)),
            ] {
                append_delta_op(&log, shard, op, payload, vec![]).await;
                if one_by_one {
                    hydrator.poll(&log).await;
                }
            }
            hydrator.poll(&log).await;
            assert_eq!(file_now(&store, 1), Some(("m".into(), id(2))));
            let token = key().token(ns_id, "n");
            let at = store.with_storage_locked(|s| s.file_named(ns_id, &token));
            assert_eq!(at.unwrap(), None);
            assert_eq!(store.get(id(1)).unwrap().node.replaced_by, Some(id(2)));
        }
    }

    /// @lemma I-V2. What the log says about an object later goes to the shard
    /// of its Create, by the key that the row keeps when the name is gone.
    #[tokio::test]
    async fn a_row_keeps_the_key_of_its_create() {
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let id = |n: u128| CompositionId(uuid::Uuid::from_u128(n));
        let at = |n: u64| {
            let payload =
                encode_composition_create_payload(id(n.into()), ns_id, 1, Some("n"), &[], None);
            let mut delta = build_delta_at_seq(n, payload);
            delta.header.hashed_key = [u8::try_from(n).unwrap(); 32];
            delta
        };
        let store = fresh_store_with_default_ns();
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
        let log = shard_log(vec![at(1), at(2)], 1, 2);
        assert_eq!(hydrator.poll(&log).await, 2);
        assert_eq!(store.get(id(1)).unwrap().hashed_key, [1; 32]);
        assert_eq!(store.get(id(2)).unwrap().hashed_key, [2; 32]);
    }

    /// A Create that is applied twice takes the name from nobody, whatever
    /// happened to it since.
    #[tokio::test]
    async fn a_repeated_create_takes_no_name() {
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let id = |n: u128| CompositionId(uuid::Uuid::from_u128(n));
        for one_by_one in [false, true] {
            let store = fresh_store_with_default_ns();
            let (log, shard) = fresh_log();
            let mut hydrator =
                CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
            let rename = enc_change(1, "f", Some("g"));
            for (op, payload) in [
                (
                    OperationType::Create,
                    enc_file(id(1), "f", NameCondition::Absent),
                ),
                (OperationType::Rename, rename),
                (
                    OperationType::Create,
                    enc_file(id(2), "f", NameCondition::Absent),
                ),
                (
                    OperationType::Create,
                    enc_file(id(1), "f", NameCondition::Absent),
                ),
            ] {
                append_delta_op(&log, shard, op, payload, vec![]).await;
                if one_by_one {
                    hydrator.poll(&log).await;
                }
            }
            hydrator.poll(&log).await;
            let at = |n: &str| store.lookup_by_name(ns_id, n, &key()).unwrap();
            assert_eq!((at("f"), at("g")), (Some(id(2)), Some(id(1))));
        }
    }

    /// Nor one that is free since: the file would leave the name it has now.
    #[tokio::test]
    async fn a_repeated_create_takes_no_free_name() {
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let id = CompositionId(uuid::Uuid::from_u128(1));
        let create = || enc_file(id, "f", NameCondition::Absent);
        for one_by_one in [false, true] {
            let store = fresh_store_with_default_ns();
            let (log, shard) = fresh_log();
            let mut hydrator =
                CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
            for (op, payload) in [
                (OperationType::Create, create()),
                (OperationType::Rename, enc_change(1, "f", Some("g"))),
                (OperationType::Create, create()),
            ] {
                append_delta_op(&log, shard, op, payload, vec![]).await;
                if one_by_one {
                    hydrator.poll(&log).await;
                }
            }
            hydrator.poll(&log).await;
            let at = |n: &str| store.lookup_by_name(ns_id, n, &key()).unwrap();
            assert_eq!((at("f"), at("g")), (None, Some(id)));
        }
    }

    /// A file that was cut to nothing is empty and has a chunk. Its row stays
    /// when it is replaced: it holds the reference.
    #[tokio::test]
    async fn an_empty_file_with_a_chunk_stays() {
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let id = |n: u128| CompositionId(uuid::Uuid::from_u128(n));
        let store = fresh_store_with_default_ns();
        let (log, shard) = fresh_log();
        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
        let empty = encode_composition_create_payload(id(1), ns_id, 0, Some("f"), &[0], None);
        append_create(
            &log,
            shard,
            empty,
            vec![ChunkRef::without_secret(ChunkId([7; 32]))],
        )
        .await;
        let flush = enc_file(id(2), "f", continues(1, 1));
        append_create(&log, shard, flush, vec![]).await;
        hydrator.poll(&log).await;
        assert_eq!(store.get(id(1)).unwrap().chunks.len(), 1);
        let now = store.lookup_by_name(ns_id, "f", &key()).unwrap();
        assert_eq!(now, Some(id(2)));
    }

    /// A directory that another one replaces is gone, and a replaced file's
    /// row stays: it holds references to chunks.
    #[tokio::test]
    async fn a_rename_removes_the_directory_it_replaces() {
        use crate::node::NodeKind;
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let id = |n: u128| CompositionId(uuid::Uuid::from_u128(n));
        let store = fresh_store_with_default_ns();
        let (log, shard) = fresh_log();
        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard).with_name_keys(source());
        for (c, name) in [(1, "a"), (2, "b")] {
            let payload = enc_node(id(c), name, NodeKind::Directory);
            append_create(&log, shard, payload, vec![]).await;
        }
        let file = encode_composition_create_payload(id(3), ns_id, 1, Some("f"), &[], None);
        append_create(&log, shard, file, vec![]).await;
        let link = enc_node(id(4), "l", NodeKind::Symlink("a".into()));
        append_create(&log, shard, link, vec![]).await;
        // Onto itself, onto a directory, onto a file. Then a file onto a
        // directory and a directory onto a symlink: nothing happens.
        for (c, name, to) in [
            (2, "b", "b"),
            (1, "a", "b"),
            (4, "l", "f"),
            (4, "f", "b"),
            (1, "b", "f"),
        ] {
            let payload = enc_change(c, name, Some(to));
            append_delta_op(&log, shard, OperationType::Rename, payload, vec![]).await;
        }
        hydrator.poll(&log).await;
        let there: Vec<_> = (1..=4).map(|c| store.get(id(c)).is_ok()).collect();
        assert_eq!(there, [true, false, true, true]);
        let at = |n: &str| store.lookup_by_name(ns_id, n, &key()).unwrap();
        assert_eq!((at("a"), at("b")), (None, Some(id(1))));
        assert_eq!((at("l"), at("f")), (None, Some(id(4))));
    }

    /// A rename moves the name in log order: the old name goes, the object
    /// that held the new one loses it, and a later write of either name wins.
    #[tokio::test]
    async fn a_rename_moves_the_name_in_log_order() {
        let store = fresh_store_with_default_ns();
        let (log, shard_id) = fresh_log();
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let id = |n: u128| CompositionId(uuid::Uuid::from_u128(n));
        let named = |c, n| encode_composition_create_payload(c, ns_id, 1, Some(n), &[], None);
        let at = |n: &str| store.lookup_by_name(ns_id, n, &key()).unwrap();
        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard_id).with_name_keys(source());

        append_create(&log, shard_id, named(id(11), "a"), vec![]).await;
        append_create(&log, shard_id, named(id(12), "b"), vec![]).await;
        append_delta_op(
            &log,
            shard_id,
            OperationType::Rename,
            enc_change(11, "a", Some("b")),
            vec![],
        )
        .await;
        assert_eq!(hydrator.poll(&log).await, 3);
        assert_eq!((at("a"), at("b")), (None, Some(id(11))));

        // "a" is written again, then the object it once named is renamed:
        // the new "a" stays.
        append_create(&log, shard_id, named(id(13), "a"), vec![]).await;
        append_delta_op(
            &log,
            shard_id,
            OperationType::Rename,
            enc_change(11, "b", Some("c")),
            vec![],
        )
        .await;
        assert_eq!(hydrator.poll(&log).await, 2);
        assert_eq!(
            (at("a"), at("b"), at("c")),
            (Some(id(13)), None, Some(id(11)))
        );

        // An object deleted before the rename does not come back.
        let delete = encode_composition_delete_payload(id(11));
        append_delta_op(&log, shard_id, OperationType::Delete, delete, vec![]).await;
        append_delta_op(
            &log,
            shard_id,
            OperationType::Rename,
            enc_change(11, "c", Some("d")),
            vec![],
        )
        .await;
        assert_eq!(hydrator.poll(&log).await, 2);
        assert_eq!((at("c"), at("d")), (None, None));
    }

    /// P4 (#226) — LWW across the drain: applying the OLDER comp's
    /// Create delta drains only that comp's overlay entries; a newer
    /// pending bind on the same name keeps shadowing until its own
    /// delta applies, after which durable + overlay converge on the
    /// newer comp.
    #[tokio::test]
    async fn hydrator_drain_keeps_newer_pending_bind_then_converges() {
        let store = fresh_store_with_default_ns();
        let (log, shard_id) = fresh_log();
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let seq_at = |ms: u64| {
            kiseki_log::intent::PerspectiveSeq(kiseki_common::time::HybridLogicalClock {
                physical_ms: ms,
                logical: 0,
                node_id: NodeId(7),
            })
        };

        let older = store
            .create_with_name_volatile(ns_id, "obj", None, vec![], 1, &key())
            .unwrap();
        let newer = store
            .create_with_name_volatile(ns_id, "obj", None, vec![], 2, &key())
            .unwrap();
        store.accept_pending(older);
        store.accept_pending(newer);

        // Apply ONLY the older comp's Create delta.
        let payload =
            encode_composition_create_payload(older, ns_id, 1, Some("obj"), &[], Some(seq_at(1)));
        append_create(&log, shard_id, payload, vec![]).await;
        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard_id).with_name_keys(source());
        assert_eq!(hydrator.poll(&log).await, 1);

        // Older is durable; newer still pending — and its bind must
        // have survived the drain (LWW by comp_id, not by name).
        assert!(store
            .with_storage_locked(|s| s.get(older).unwrap())
            .is_some());
        assert_eq!(store.pending_len(), 1);
        assert_eq!(
            store.pending_named(ns_id, "obj", &key()),
            vec![newer],
            "drain of the older comp dropped the newer pending bind",
        );

        // Now the newer comp's delta applies — full convergence.
        let payload =
            encode_composition_create_payload(newer, ns_id, 2, Some("obj"), &[], Some(seq_at(2)));
        append_create(&log, shard_id, payload, vec![]).await;
        assert_eq!(hydrator.poll(&log).await, 1);

        assert_eq!(store.pending_len(), 0);
        assert_eq!(
            store.lookup_by_name(ns_id, "obj", &key()).unwrap(),
            Some(newer),
            "durable name index must converge on the newer comp (seq LWW)",
        );
        assert_eq!(store.get(newer).unwrap().size, 2);
    }

    /// The Content-Type of an object is in its Create, so every node stores it,
    /// sealed (I-L7), also for an object without a name.
    #[tokio::test]
    async fn an_object_has_its_content_type_from_the_log() {
        let store = fresh_store_with_default_ns();
        let (log, shard_id) = fresh_log();
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let id = |n| CompositionId(uuid::Uuid::from_u128(n));
        let node = crate::node::NodeCreate {
            content_type: Some("application/json".into()),
            ..Default::default()
        };
        for (n, name) in [(1, Some("obj")), (2, None)] {
            let mut payload = encode_composition_create_payload(id(n), ns_id, 64, name, &[], None);
            let nothing = RightsNote::default();
            crate::composition::describe_object(&mut payload, &node, &nothing).unwrap();
            append_create(&log, shard_id, payload, vec![]).await;
        }
        let mut hydrator =
            CompositionHydrator::new(Arc::clone(&store), shard_id).with_name_keys(source());
        assert_eq!(hydrator.poll(&log).await, 2);
        for n in [1, 2] {
            let stored = content_type(&store, id(n));
            assert_eq!(stored.as_deref(), Some("application/json"));
        }
    }

    // ADR-040 §D6.2 (#370): a hydrator halted on a pruned log pulls the
    // shard base from a peer and resumes.

    fn shard_log(deltas: Vec<Delta>, earliest: u64, tip: u64) -> GapInjectingLog {
        GapInjectingLog {
            deltas: std::sync::Mutex::new(deltas),
            tip: kiseki_common::ids::SequenceNumber(tip),
            earliest_visible: kiseki_common::ids::SequenceNumber(earliest),
            shard_id: ShardId(uuid::Uuid::from_u128(1)),
            tenant_id: OrgId(uuid::Uuid::from_u128(1)),
            born: Vec::new(),
            others: Vec::new(),
            owed: std::sync::Mutex::default(),
            pins: std::sync::Mutex::default(),
            pinned_while_read: std::sync::Mutex::default(),
            closed: Vec::new(),
        }
    }

    /// A donor that hydrated deltas 1..=9 of shard 1, one composition each.
    async fn donor_at_9() -> (Arc<CompositionStore>, Vec<CompositionId>) {
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        let ids: Vec<CompositionId> = (0..9)
            .map(|_| CompositionId(uuid::Uuid::new_v4()))
            .collect();
        let deltas = ids
            .iter()
            .enumerate()
            .map(|(i, id)| build_delta_at_seq(i as u64 + 1, enc_create(*id, ns, 100)))
            .collect();
        let donor = fresh_store_with_default_ns();
        let log = shard_log(deltas, 1, 9);
        let mut h = CompositionHydrator::new(Arc::clone(&donor), ShardId(uuid::Uuid::from_u128(1)))
            .with_name_keys(source());
        while h.poll(&log).await > 0 {}
        assert_eq!(h.last_applied(), kiseki_common::ids::SequenceNumber(9));
        (donor, ids)
    }

    fn in_process_fetch(donor: Arc<CompositionStore>) -> crate::base_transfer::BaseFetchFn {
        let svc = Arc::new(crate::base_transfer::BaseExportService::new(donor));
        let call: crate::base_transfer::PageCallFn = Arc::new(move |_peer, shard, req| {
            let svc = Arc::clone(&svc);
            Box::pin(async move {
                svc.serve(shard, &req)
                    .ok_or_else(|| std::io::Error::other("undecodable request"))
            })
        });
        Arc::new(move |shard, at_least| {
            let call = Arc::clone(&call);
            Box::pin(async move {
                let peers = ["donor".to_owned()];
                crate::base_transfer::pull_shard_base(shard, at_least, &peers, &call).await
            })
        })
    }

    #[tokio::test]
    async fn a_halted_hydrator_installs_the_pulled_base_and_resumes_after_it() {
        let (donor, ids) = donor_at_9().await;
        // The receiver lost its store; the log kept only delta 10.
        let store = fresh_store_with_default_ns();
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        let tenth = CompositionId(uuid::Uuid::new_v4());
        let log = shard_log(
            vec![build_delta_at_seq(10, enc_create(tenth, ns, 100))],
            10,
            10,
        );
        let mut h = CompositionHydrator::new(Arc::clone(&store), ShardId(uuid::Uuid::from_u128(1)))
            .with_name_keys(source())
            .with_base_fetch(in_process_fetch(donor));

        assert_eq!(h.poll(&log).await, 0);
        assert!(h.halted(), "deltas 1-9 are gone: a gap");
        assert!(
            h.poll(&log).await > 0,
            "the halted hydrator pulls and installs"
        );
        assert!(!h.halted());
        assert_eq!(h.last_applied(), kiseki_common::ids::SequenceNumber(9));
        h.poll(&log).await;
        assert_eq!(h.last_applied(), kiseki_common::ids::SequenceNumber(10));
        for id in ids.iter().chain(std::iter::once(&tenth)) {
            assert!(store.get(*id).is_ok(), "composition {} missing", id.0);
        }
        assert!(
            !store.with_storage_locked(|s| s.halted(ShardId(uuid::Uuid::from_u128(1))).unwrap())
        );
    }

    #[tokio::test]
    async fn a_base_that_ends_before_the_retained_log_is_not_installed() {
        let (donor, _) = donor_at_9().await;
        let store = fresh_store_with_default_ns();
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        // The log starts at 12, so a base at 9 leaves 10 and 11 missing.
        let log = shard_log(
            vec![build_delta_at_seq(
                12,
                enc_create(CompositionId(uuid::Uuid::new_v4()), ns, 1),
            )],
            12,
            12,
        );
        let mut h = CompositionHydrator::new(Arc::clone(&store), ShardId(uuid::Uuid::from_u128(1)))
            .with_name_keys(source())
            .with_base_fetch(in_process_fetch(donor));
        h.poll(&log).await;
        assert!(h.halted());
        assert_eq!(h.poll(&log).await, 0);
        assert!(
            h.halted(),
            "a base that leaves a gap must not clear the halt"
        );
        assert_eq!(h.last_applied(), kiseki_common::ids::SequenceNumber(0));
        assert_eq!(store.count().unwrap(), 0);
    }

    // I-V4, ADR-060 D4: this node keeps the state that a pin is about.

    const FIRST: ShardId = ShardId(uuid::Uuid::from_u128(1));

    fn pin_at(position: u64) -> PinEntry {
        PinEntry {
            asked: AskedPin {
                id: uuid::Uuid::new_v4(),
                tenant: OrgId(uuid::Uuid::from_u128(1)),
                namespace: NamespaceId(uuid::Uuid::from_u128(2)),
                ttl_ms: 60_000,
            },
            position: SequenceNumber(position),
            range: ([0; 32], [0xff; 32]),
            born_of: Vec::new(),
        }
    }

    /// Creates of the objects 1 to 5, each with its number as its name, and then the
    /// removal of the first.
    fn five_and_a_removal() -> Vec<Delta> {
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        let id = |n: u64| CompositionId(uuid::Uuid::from_u128(u128::from(n)));
        let create = |n: u64| {
            let name = n.to_string();
            encode_composition_create_payload(id(n), ns, n, Some(&name), &[], None)
        };
        let mut all: Vec<_> = (1..=5).map(|n| build_delta_at_seq(n, create(n))).collect();
        let mut removal = build_delta_at_seq(6, encode_composition_delete_payload(id(1)));
        removal.header.operation = OperationType::Delete;
        all.push(removal);
        all
    }

    /// Which of the objects 1 to 6 the state has, by id, by name and in the list.
    fn has(state: &dyn crate::persistent::Frozen) -> Vec<u128> {
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        let id = |n: u128| CompositionId(uuid::Uuid::from_u128(n));
        let mut listed = Vec::new();
        let mut each = |bound: crate::persistent::Bound| {
            let (row, shard) = state.row(bound.object)?.unwrap();
            assert_eq!((row.id, shard), (bound.object, FIRST));
            let by_name = state.named(ns, &bound.name.token)?;
            assert_eq!(by_name.as_ref(), Some(&bound));
            let name = state.name_of(bound.object)?;
            assert_eq!(name, Some((ns, bound.name.token)));
            listed.push(bound.object.0.as_u128());
            Ok(())
        };
        state.names(ns, &([0; 32], [0xff; 32]), &mut each).unwrap();
        listed.sort_unstable();
        let there = |n: &u128| state.row(id(*n)).unwrap().is_some();
        let rows: Vec<u128> = (1..=6).filter(there).collect();
        assert_eq!(rows, listed);
        rows
    }

    /// One store of each kind, and what the second one lives in.
    fn both_stores() -> (Vec<Arc<CompositionStore>>, tempfile::TempDir) {
        let base = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, Into::into);
        let dir = tempfile::tempdir_in(base).unwrap();
        let disk = crate::persistent::FjallStorage::open(dir.path()).unwrap();
        let disk = CompositionStore::with_storage(Box::new(disk));
        add_default_ns(&disk);
        (vec![fresh_store_with_default_ns(), Arc::new(disk)], dir)
    }

    #[tokio::test]
    async fn a_pin_has_the_state_at_its_position_and_no_later_one() {
        let (stores, _dir) = both_stores();
        for store in stores {
            let log = shard_log(five_and_a_removal(), 1, 6);
            // Two at one place, and one that comes while the hydrator reads the log.
            log.pins.lock().unwrap().extend([pin_at(5), pin_at(5)]);
            *log.pinned_while_read.lock().unwrap() = Some(pin_at(3));
            let mut h =
                CompositionHydrator::new(Arc::clone(&store), FIRST).with_name_keys(source());
            while h.poll(&log).await > 0 {}
            assert_eq!(h.last_applied(), SequenceNumber(6));

            let pinned = store.pinned();
            let at = |n| pinned.at(FIRST, SequenceNumber(n));
            assert_eq!(has(&*at(3).unwrap()), [1, 2, 3]);
            assert_eq!(has(&*at(5).unwrap()), [1, 2, 3, 4, 5]);
            let position = at(5).unwrap().applied(FIRST).unwrap();
            assert_eq!(position, Some(SequenceNumber(5)));
            for none in [0, 1, 2, 4, 6] {
                assert!(at(none).is_none(), "nothing asked for {none}");
            }

            // One pin of the two at 5 ends, then the other.
            log.pins.lock().unwrap().remove(0);
            h.poll(&log).await;
            assert!(at(5).is_some() && at(3).is_some());
            log.pins.lock().unwrap().retain(|p| p.position.0 == 3);
            h.poll(&log).await;
            assert!(at(5).is_none() && at(3).is_some());
            pinned.forget(FIRST);
            assert!(at(3).is_none());
        }
    }

    #[tokio::test]
    async fn a_pin_where_the_node_is_has_its_state_and_one_behind_it_has_none() {
        let (stores, _dir) = both_stores();
        for store in stores {
            let mut deltas = five_and_a_removal();
            let sixth = deltas.pop();
            let log = shard_log(deltas, 1, 6);
            let mut h =
                CompositionHydrator::new(Arc::clone(&store), FIRST).with_name_keys(source());
            while h.poll(&log).await > 0 {}
            log.pins.lock().unwrap().extend([pin_at(2), pin_at(5)]);
            log.deltas.lock().unwrap().extend(sixth);
            while h.poll(&log).await > 0 {}
            assert_eq!(h.last_applied(), SequenceNumber(6));
            let at = |n| store.pinned().at(FIRST, SequenceNumber(n));
            assert!(at(2).is_none(), "the node had gone past it");
            assert_eq!(has(&*at(5).unwrap()), [1, 2, 3, 4, 5]);
        }
    }

    /// Rows of a shard that comes from this one can be further here than its log is.
    #[tokio::test]
    async fn a_state_that_only_a_base_can_bring_on_is_none() {
        let (stores, _dir) = both_stores();
        for store in stores {
            let log = shard_log(five_and_a_removal(), 1, 6);
            let mut h =
                CompositionHydrator::new(Arc::clone(&store), FIRST).with_name_keys(source());
            while h.poll(&log).await > 0 {}
            let held = |from: u64| {
                store.with_storage_locked(|s| {
                    s.need_base(FIRST, SequenceNumber(from)).unwrap();
                    let stop = store.pinned().hold(
                        FIRST,
                        SequenceNumber(6),
                        &[pin_at(6)],
                        std::time::Instant::now(),
                        s,
                    );
                    assert_eq!(stop.unwrap(), None);
                });
                store.pinned().at(FIRST, SequenceNumber(6)).is_some()
            };
            assert!(!held(7));
            // The position that the hydrator believes in is not enough either.
            store.with_storage_locked(|s| {
                let pinned = store.pinned();
                pinned
                    .hold(
                        FIRST,
                        SequenceNumber(4),
                        &[pin_at(4)],
                        std::time::Instant::now(),
                        s,
                    )
                    .unwrap();
                assert!(pinned.at(FIRST, SequenceNumber(4)).is_none());
            });
        }
    }

    /// GH #540: a donor that was away too, or has not caught up, does not
    /// keep the pull from the one that can help.
    #[tokio::test]
    async fn a_donor_whose_base_ends_too_early_is_passed_over() {
        let (behind, _) = donor_at_9().await;
        let (ahead, _) = donor_at_9().await;
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let advance = crate::persistent::HydrationBatch::advance(shard, SequenceNumber(12));
        let done = ahead.with_storage_locked(|s| s.apply_hydration_batch(advance));
        done.unwrap();
        let export = crate::base_transfer::BaseExportService::new;
        let donors = Arc::new([export(behind), export(ahead)]);
        let call: crate::base_transfer::PageCallFn = Arc::new(move |peer, shard, req| {
            let donors = Arc::clone(&donors);
            Box::pin(async move {
                let donor = &donors[usize::from(peer == "ahead")];
                Ok(donor.serve(shard, &req).unwrap())
            })
        });
        let peers = ["behind".to_owned(), "ahead".to_owned()];
        let pull = |at| {
            let (peers, call) = (peers.clone(), Arc::clone(&call));
            async move {
                crate::base_transfer::pull_shard_base(shard, SequenceNumber(at), &peers, &call)
                    .await
            }
        };
        assert_eq!(pull(9).await.unwrap().last_applied, SequenceNumber(9));
        assert_eq!(pull(10).await.unwrap().last_applied, SequenceNumber(12));
        let err = pull(13).await.unwrap_err();
        assert!(
            err.contains("ends at 9") && err.contains("ends at 12"),
            "{err}"
        );
    }

    /// GH #540: a node that was away while a namespace was created, or its
    /// policy changed, learns of it from the base: the delta is pruned.
    #[tokio::test]
    async fn a_base_brings_the_namespaces_its_log_recorded() {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let backends = |i: usize| -> [Box<dyn crate::persistent::CompositionStorage>; 2] {
            [
                Box::new(crate::persistent::MemoryStorage::new()),
                Box::new(crate::persistent::FjallStorage::open(dirs[i].path()).unwrap()),
            ]
        };
        let ns = |n: u128, shard: u128| Namespace {
            id: NamespaceId(uuid::Uuid::from_u128(n)),
            shard_id: ShardId(uuid::Uuid::from_u128(shard)),
            read_only: true,
            ..fresh_store_with_default_ns().list_namespaces()[0].clone()
        };
        for (donor, receiver) in backends(0).into_iter().zip(backends(1)) {
            let donor = Arc::new(CompositionStore::with_storage(donor));
            let mut batch = crate::persistent::HydrationBatch::advance(shard, SequenceNumber(9));
            batch.namespaces = vec![ns(0x540, 1), ns(0x541, 2)];
            donor
                .with_storage_locked(|s| s.apply_hydration_batch(batch))
                .unwrap();
            let store = Arc::new(CompositionStore::with_storage(receiver));
            let mut h = CompositionHydrator::new(Arc::clone(&store), shard)
                .with_name_keys(source())
                .with_base_fetch(in_process_fetch(donor));
            let log = shard_log(vec![], 10, 9);
            while h.last_applied().0 < 9 {
                assert!(h.poll(&log).await > 0 || h.halted_cache, "no base came");
            }
            assert_eq!(store.namespace(ns(0x540, 1).id), Some(ns(0x540, 1)));
            assert_eq!(store.namespace(ns(0x541, 2).id), None, "another shard's");
            let recorded = store.with_storage_locked(|s| s.namespaces().unwrap());
            assert_eq!(recorded, [ns(0x540, 1)], "lost at the next restart");
        }
    }

    #[tokio::test]
    async fn a_donor_whose_own_hydrator_is_halted_refuses_to_serve() {
        let (donor, _) = donor_at_9().await;
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let mut halt = crate::persistent::HydrationBatch::advance(
            shard,
            kiseki_common::ids::SequenceNumber(9),
        );
        halt.halted = Some(true);
        donor
            .with_storage_locked(|s| s.apply_hydration_batch(halt))
            .unwrap();
        let fetch = in_process_fetch(donor);
        let err = fetch(shard, SequenceNumber(1)).await.unwrap_err();
        assert!(err.contains("halted"), "{err}");
    }

    /// I-V2: a held row whose Create is folded into a pulled base is stored
    /// by the install; its delta will not come to drain it.
    #[tokio::test]
    async fn a_base_install_drains_the_rows_it_brings() {
        let (donor, ids) = donor_at_9().await;
        let store = fresh_store_with_default_ns();
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        let not_in_base = CompositionId(uuid::Uuid::new_v4());
        store.hold_at(ids[3], ns, vec![], 100).unwrap();
        store.hold_at(not_in_base, ns, vec![], 100).unwrap();
        // ADR-047 R3-6: so are completions that were refused, and not held.
        let upload = store.start_multipart(ns).unwrap();
        for id in [ids[2], not_in_base] {
            store.completion_sent(
                &upload,
                id,
                &crate::log_bridge::any_intent(),
                &RightsNote::default(),
            );
        }
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let mut h = CompositionHydrator::new(Arc::clone(&store), shard)
            .with_name_keys(source())
            .with_base_fetch(in_process_fetch(donor));
        let log = shard_log(vec![], 10, 9);
        while h.last_applied().0 < 9 {
            assert!(h.poll(&log).await > 0 || h.halted_cache, "no base came");
        }
        assert!(store.get(ids[3]).is_ok());
        assert_eq!(store.pending_len(), 1);
        assert!(store.get_written(not_in_base).is_ok());
        assert!(store.is_completion_logged(ids[2]));
        assert!(!store.is_completion_logged(not_in_base));
    }

    /// I-CP6: the retry budget is time at the loop's interval. A waiting
    /// read makes the loop poll much faster and must not use it up.
    #[tokio::test]
    async fn fast_polls_count_as_one_retry() {
        let store = fresh_store_with_default_ns();
        let (log, shard_id) = fresh_log();
        let id = CompositionId(uuid::Uuid::from_u128(9));
        let unknown = NamespaceId(uuid::Uuid::from_u128(99));
        append_create(&log, shard_id, enc_create(id, unknown, 1), vec![]).await;
        let retries = || {
            let stuck = store.with_storage_locked(|s| s.stuck_state(shard_id).unwrap());
            stuck.map(|(_, n)| n)
        };
        let mut h = CompositionHydrator::new(Arc::clone(&store), shard_id)
            .with_name_keys(source())
            .with_retry_interval(std::time::Duration::from_secs(3600));
        for _ in 0..20 {
            assert_eq!(h.poll(&log).await, 0);
        }
        assert_eq!(retries(), Some(1));
        h = h.with_retry_interval(std::time::Duration::ZERO);
        h.poll(&log).await;
        assert_eq!(retries(), Some(2));
    }

    #[tokio::test]
    async fn a_base_larger_than_a_page_arrives_whole() {
        let n = crate::base_transfer::PAGE_ROWS * 2 + 88;
        let ns = NamespaceId(uuid::Uuid::from_u128(2));
        let ids: Vec<CompositionId> = (0..n)
            .map(|_| CompositionId(uuid::Uuid::new_v4()))
            .collect();
        let deltas = ids
            .iter()
            .enumerate()
            .map(|(i, id)| build_delta_at_seq(i as u64 + 1, enc_create(*id, ns, 1)))
            .collect();
        let donor = fresh_store_with_default_ns();
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let mut h = CompositionHydrator::new(Arc::clone(&donor), shard).with_name_keys(source());
        let log = shard_log(deltas, 1, n as u64);
        while h.poll(&log).await > 0 {}
        let fetch = in_process_fetch(donor);
        let base = fetch(shard, SequenceNumber(1)).await.unwrap();
        assert_eq!(base.compositions.len(), n);
        assert_eq!(
            base.last_applied,
            kiseki_common::ids::SequenceNumber(n as u64)
        );
    }

    mod as_files;
    mod replaced;
    mod rights;
    mod split;
}
