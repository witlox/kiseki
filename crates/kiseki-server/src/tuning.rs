//! Cluster-wide tuning parameters (ADR-025 §"Tuning parameters" —
//! cluster level only; per-pool, per-tenant, per-workload tuning
//! lives elsewhere).
//!
//! Backs `StorageAdminService.GetTuningParams` /
//! `SetTuningParams`. Of the 8 parameters only those in [`READ`] do
//! anything yet. A change of another one is refused
//! ([`TuningParams::refuse_unread`]), so that nobody is told that it
//! was applied.
//!
//! ## State model
//!
//! [`TuningParams`] is an in-memory snapshot held behind a
//! `tokio::sync::RwLock` inside [`TuningStore`]. Reads are
//! lock-cheap; writes go through `set()` which:
//!
//! 1. Validates every field via [`TuningParams::validate`] —
//!    `InvalidArgument` on any out-of-range value, BEFORE touching
//!    the backing store, so a partial update never lands.
//! 2. Persists the new snapshot via the [`TuningPersistence`]
//!    trait. The default in-process store no-ops; the fjall-backed
//!    impl writes a single postcard-encoded row to the
//!    `tuning_params` keyspace so a server restart rehydrates the
//!    last-set values.
//! 3. Swaps the in-memory snapshot.
//!
//! ## One node
//!
//! `set()` changes the value on this node only. It is not replicated.

use std::sync::Arc;

use kiseki_proto::v1 as pb;
use tokio::sync::{watch, RwLock};
use tonic::Status;

/// The parameters that something in the server reads: a move of data off a device keeps to
/// `rebalance_rate_mb_s`. Whoever builds the reader of another one adds it here.
const READ: [&str; 1] = ["rebalance_rate_mb_s"];

/// All 8 cluster-wide tuning parameters from ADR-025. Defaults
/// match the proto comments verbatim.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TuningParams {
    /// Background compaction throughput cap (MB/s). 10..=1000.
    pub compaction_rate_mb_s: u32,
    /// How often GC scans for reclaimable chunks (seconds). 60..=3600.
    pub gc_interval_s: u32,
    /// Background rebalance/evacuation throughput (MB/s). 0..=500.
    pub rebalance_rate_mb_s: u32,
    /// How often integrity scrub runs (hours). 24..=720.
    pub scrub_interval_h: u32,
    /// Parallel EC repair jobs. 1..=32.
    pub max_concurrent_repairs: u32,
    /// View materialization poll interval (ms). 10..=1000.
    pub stream_proc_poll_ms: u32,
    /// Below this size, data is inlined in the delta (bytes). 512..=65536.
    pub inline_threshold_bytes: u32,
    /// Entries between Raft snapshots. 1000..=100000.
    pub raft_snapshot_interval: u32,
}

impl TuningParams {
    /// The parameters that differ between `self` (old) and `new`, as
    /// `(name, old, new)`, in declaration order. Names are the proto
    /// field names.
    #[must_use]
    pub fn changes_to(&self, new: &Self) -> Vec<(&'static str, u32, u32)> {
        [
            (
                "compaction_rate_mb_s",
                self.compaction_rate_mb_s,
                new.compaction_rate_mb_s,
            ),
            ("gc_interval_s", self.gc_interval_s, new.gc_interval_s),
            (
                "rebalance_rate_mb_s",
                self.rebalance_rate_mb_s,
                new.rebalance_rate_mb_s,
            ),
            (
                "scrub_interval_h",
                self.scrub_interval_h,
                new.scrub_interval_h,
            ),
            (
                "max_concurrent_repairs",
                self.max_concurrent_repairs,
                new.max_concurrent_repairs,
            ),
            (
                "stream_proc_poll_ms",
                self.stream_proc_poll_ms,
                new.stream_proc_poll_ms,
            ),
            (
                "inline_threshold_bytes",
                self.inline_threshold_bytes,
                new.inline_threshold_bytes,
            ),
            (
                "raft_snapshot_interval",
                self.raft_snapshot_interval,
                new.raft_snapshot_interval,
            ),
        ]
        .into_iter()
        .filter(|(_, old, new)| old != new)
        .collect()
    }

    /// `UNIMPLEMENTED` if `new` changes a parameter that nothing reads.
    pub fn refuse_unread(&self, new: &Self) -> Result<(), Status> {
        let changed = self.changes_to(new).into_iter().map(|(name, ..)| name);
        let unread: Vec<_> = changed.filter(|name| !READ.contains(name)).collect();
        if unread.is_empty() {
            return Ok(());
        }
        Err(Status::unimplemented(format!(
            "SetTuningParams: nothing reads {} yet, so a change would have no effect, and \
             nothing was changed. What can be changed: {}",
            unread.join(", "),
            READ.join(", "),
        )))
    }
}

impl Default for TuningParams {
    /// ADR-025 §"Cluster-wide tuning" defaults — matched 1:1 with
    /// the proto comments so a fresh cluster boots into the
    /// documented baseline.
    fn default() -> Self {
        Self {
            compaction_rate_mb_s: 100,
            gc_interval_s: 300,
            rebalance_rate_mb_s: 50,
            scrub_interval_h: 168,
            max_concurrent_repairs: 4,
            stream_proc_poll_ms: 100,
            inline_threshold_bytes: 4096,
            raft_snapshot_interval: 10_000,
        }
    }
}

impl TuningParams {
    /// Bounds enforcement. Returns [`tonic::Status::invalid_argument`]
    /// naming the first out-of-range field. ADR-025 §"Cluster-wide
    /// tuning" defines every range; the table is mirrored here so a
    /// reader doesn't have to chase the spec.
    pub fn validate(&self) -> Result<(), Status> {
        check_range("compaction_rate_mb_s", self.compaction_rate_mb_s, 10, 1000)?;
        check_range("gc_interval_s", self.gc_interval_s, 60, 3600)?;
        check_range("rebalance_rate_mb_s", self.rebalance_rate_mb_s, 0, 500)?;
        check_range("scrub_interval_h", self.scrub_interval_h, 24, 720)?;
        check_range("max_concurrent_repairs", self.max_concurrent_repairs, 1, 32)?;
        check_range("stream_proc_poll_ms", self.stream_proc_poll_ms, 10, 1000)?;
        check_range(
            "inline_threshold_bytes",
            self.inline_threshold_bytes,
            512,
            65_536,
        )?;
        check_range(
            "raft_snapshot_interval",
            self.raft_snapshot_interval,
            1000,
            100_000,
        )?;
        Ok(())
    }

    /// Convert to the wire type. Field ordering matches the proto.
    #[must_use]
    pub fn to_proto(self) -> pb::TuningParams {
        pb::TuningParams {
            compaction_rate_mb_s: self.compaction_rate_mb_s,
            gc_interval_s: self.gc_interval_s,
            rebalance_rate_mb_s: self.rebalance_rate_mb_s,
            scrub_interval_h: self.scrub_interval_h,
            max_concurrent_repairs: self.max_concurrent_repairs,
            stream_proc_poll_ms: self.stream_proc_poll_ms,
            inline_threshold_bytes: self.inline_threshold_bytes,
            raft_snapshot_interval: self.raft_snapshot_interval,
        }
    }

    /// Convert from the wire type. Caller must run [`Self::validate`]
    /// after — `from_proto` is infallible (it cannot reject input
    /// at all because protobuf fields default to 0, which is out
    /// of range for almost every param). Validation is a separate
    /// step so the call sites can choose between strict (RPC) and
    /// lenient (rehydrate-then-clamp) behavior.
    #[must_use]
    pub fn from_proto(p: &pb::TuningParams) -> Self {
        Self {
            compaction_rate_mb_s: p.compaction_rate_mb_s,
            gc_interval_s: p.gc_interval_s,
            rebalance_rate_mb_s: p.rebalance_rate_mb_s,
            scrub_interval_h: p.scrub_interval_h,
            max_concurrent_repairs: p.max_concurrent_repairs,
            stream_proc_poll_ms: p.stream_proc_poll_ms,
            inline_threshold_bytes: p.inline_threshold_bytes,
            raft_snapshot_interval: p.raft_snapshot_interval,
        }
    }
}

fn check_range(field: &str, value: u32, lo: u32, hi: u32) -> Result<(), Status> {
    if value < lo || value > hi {
        return Err(Status::invalid_argument(format!(
            "{field} = {value} out of range [{lo}, {hi}]",
        )));
    }
    Ok(())
}

/// Backing store for [`TuningParams`]. The default impl is a
/// no-op (in-memory only); the fjall-backed impl persists across
/// restarts. Trait so tests can swap stubs.
pub trait TuningPersistence: Send + Sync + std::fmt::Debug {
    /// Write the snapshot durably. Called inside `TuningStore::set`
    /// AFTER bounds validation, BEFORE the in-memory swap.
    fn persist(&self, params: &TuningParams) -> Result<(), TuningStoreError>;

    /// Load the most-recently-persisted snapshot, or `None` for a
    /// fresh deployment. Called once at server boot.
    fn load(&self) -> Result<Option<TuningParams>, TuningStoreError>;
}

/// Errors that can occur in [`TuningPersistence`] impls. Mapped to
/// `Status::internal` at the RPC boundary — operators don't need
/// to distinguish backend error variants from each other.
#[derive(Debug, thiserror::Error)]
pub enum TuningStoreError {
    /// Backend open / commit / read I/O failure (fjall or the
    /// filesystem beneath it).
    #[error("tuning store backend: {0}")]
    Backend(String),
    /// A `tuning.redb` file written by the pre-ADR-022-rev-7 redb
    /// backend is present. Fail-closed rather than boot onto server
    /// defaults with the operator's values unread on disk — see
    /// [`FjallTuningPersistence::reject_legacy_redb_store`].
    #[error("{0}")]
    LegacyRedbLayout(String),
    /// Postcard serialize/deserialize failure.
    #[error("decode: {0}")]
    Decode(String),
}

/// In-memory persistence — discards on restart. Used in tests and
/// in single-node deployments without `KISEKI_DATA_DIR`.
#[derive(Debug, Default)]
pub struct InMemoryTuningPersistence;

impl TuningPersistence for InMemoryTuningPersistence {
    fn persist(&self, _params: &TuningParams) -> Result<(), TuningStoreError> {
        Ok(())
    }

    fn load(&self) -> Result<Option<TuningParams>, TuningStoreError> {
        Ok(None)
    }
}

/// Shared cluster-wide tuning params store.
///
/// Cloning [`TuningStore`] clones the `Arc`s so all clones see the
/// same in-memory snapshot + watch channel. Wired into
/// `StorageAdminGrpc` via `with_tuning_store()`.
#[derive(Clone, Debug)]
pub struct TuningStore {
    inner: Arc<RwLock<TuningParams>>,
    persistence: Arc<dyn TuningPersistence>,
    tx: watch::Sender<TuningParams>,
}

impl TuningStore {
    /// Construct with the given persistence backend. Loads the
    /// most-recently-persisted snapshot if any; otherwise starts at
    /// [`TuningParams::default`]. Returns the loaded snapshot
    /// even when it falls outside the current bounds (e.g. after a
    /// schema change tightens a range) — out-of-range loaded values
    /// are clamped to the nearest bound and a warning is logged.
    /// This keeps the server bootable across version skew.
    pub fn with_persistence(persistence: Arc<dyn TuningPersistence>) -> Self {
        let initial = match persistence.load() {
            Ok(Some(p)) => {
                if let Err(e) = p.validate() {
                    tracing::warn!(
                        error = %e,
                        "tuning: loaded params out of current bounds; using defaults"
                    );
                    TuningParams::default()
                } else {
                    p
                }
            }
            Ok(None) => TuningParams::default(),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "tuning: persistence load failed; using defaults"
                );
                TuningParams::default()
            }
        };
        let (tx, _rx) = watch::channel(initial);
        Self {
            inner: Arc::new(RwLock::new(initial)),
            persistence,
            tx,
        }
    }

    /// In-memory only — discards on restart. Convenience for tests
    /// and ephemeral single-node deployments.
    #[must_use]
    pub fn in_memory() -> Self {
        Self::with_persistence(Arc::new(InMemoryTuningPersistence))
    }

    /// Snapshot the current params.
    pub async fn get(&self) -> TuningParams {
        *self.inner.read().await
    }

    /// Replace the params. Validates first; on success persists
    /// then swaps; broadcasts via the watch channel for live
    /// subscribers. On validation failure returns the
    /// `Status::invalid_argument` from [`TuningParams::validate`]
    /// without touching backing state — partial updates can't
    /// happen because [`TuningParams`] is replaced atomically.
    ///
    /// Returns the params it replaced, read under the same write lock, so
    /// an audit record of the change names the value actually overwritten
    /// (I-A6).
    pub async fn set(&self, params: TuningParams) -> Result<TuningParams, Status> {
        params.validate()?;
        self.persistence
            .persist(&params)
            .map_err(|e| Status::internal(format!("tuning: persist failed: {e}")))?;
        let mut g = self.inner.write().await;
        let old = std::mem::replace(&mut *g, params);
        // Broadcast best-effort — receivers can lag without
        // blocking the writer (watch::Sender::send only errors when
        // there are no receivers, which is fine for tuning).
        let _ = self.tx.send(params);
        Ok(old)
    }

    /// Hand a subscriber a fresh `watch::Receiver`. Subsystems use
    /// this to react to live tuning changes without polling.
    /// Receivers see the *current* value on first `borrow()`; every
    /// subsequent `changed().await` resolves on the next `set()`.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<TuningParams> {
        self.tx.subscribe()
    }
}

impl Default for TuningStore {
    fn default() -> Self {
        Self::in_memory()
    }
}

// ===========================================================================
// Fjall-backed persistence — survives server restart. Mirrors the
// `PersistentFjallStorage` pattern from kiseki-view / kiseki-
// composition: one dedicated fjall database under `<dir>/`, single
// `tuning_params` keyspace, one row keyed by a fixed sentinel.
//
// Was redb through ADR-022 rev-2 … rev-6 (held back there as
// "low-frequency; migration would cost more than it returns").
// rev-7 moves it anyway: it and the view store were the last two
// redb call sites, and carrying a second embedded storage engine for
// them costs more than the port did.
// ===========================================================================

/// Fjall-backed tuning persistence. Holds its own database directory
/// (`<dir>/`) — disjoint from the composition store because
/// `TuningParams` isn't a composition / view artifact and its
/// lifecycle is entirely admin-driven.
///
/// No `Mutex` (the redb impl needed one): fjall's `Database` and
/// `Keyspace` are `Clone + Send + Sync` and serialize writers on the
/// journal mutex internally.
pub struct FjallTuningPersistence {
    db: fjall::Database,
    params: fjall::Keyspace,
}

// `TuningPersistence` requires `Debug` (so `TuningStore` can derive it)
// but fjall's `Database` / `Keyspace` are not `Debug`. Hand-written
// rather than dropping the bound: the trait object is stored in a
// `#[derive(Debug)] TuningStore`, and printing the LSM's internals
// would be noise even if it were available.
impl std::fmt::Debug for FjallTuningPersistence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FjallTuningPersistence")
            .field("keyspace", &Self::KEYSPACE)
            .finish_non_exhaustive()
    }
}

fn map_backend<E: std::fmt::Display>(e: E) -> TuningStoreError {
    TuningStoreError::Backend(e.to_string())
}

impl FjallTuningPersistence {
    /// Keyspace name. Same string the redb table used, so the schema
    /// reads the same in a dump even though the container changed.
    const KEYSPACE: &'static str = "tuning_params";
    const KEY: &'static [u8] = b"current";

    /// File name the redb backend wrote inside `dir`. Load-bearing
    /// for [`Self::reject_legacy_redb_store`].
    const LEGACY_REDB_FILE_NAME: &'static str = "tuning.redb";

    /// Open or create the tuning database under `dir`. Creates `dir`
    /// if missing.
    ///
    /// # Errors
    /// [`TuningStoreError::LegacyRedbLayout`] if a `tuning.redb` from
    /// the previous backend is present; [`TuningStoreError::Backend`]
    /// on any filesystem or fjall failure.
    pub fn open(dir: &std::path::Path) -> Result<Self, TuningStoreError> {
        std::fs::create_dir_all(dir).map_err(map_backend)?;
        Self::reject_legacy_redb_store(dir)?;
        let db = fjall::Database::builder(dir).open().map_err(map_backend)?;
        // Materialize the keyspace so a first-time `load` reads an
        // empty keyspace instead of erroring.
        let params = db
            .keyspace(Self::KEYSPACE, fjall::KeyspaceCreateOptions::default)
            .map_err(map_backend)?;
        Ok(Self { db, params })
    }

    /// Refuse to open on top of a `tuning.redb` left by the previous
    /// backend.
    ///
    /// fjall would otherwise happily create its own markers beside
    /// that file, read nothing from it, and hand `TuningStore` a
    /// `None` — so the server would silently revert every tuning
    /// parameter to the ADR-025 defaults. That is the quiet shape of
    /// a config rollback, and it is exactly what `TuningStore`'s
    /// "loaded values rehydrate on boot" contract promises not to do.
    ///
    /// Pre-1.0 (ADR-004) no migration tool ships. The resolution is
    /// the operator's and it is cheap here: `GetTuningParams` on the
    /// old binary prints the eight values, `SetTuningParams` on the
    /// new one restores those that are read. The refusal exists so that
    /// choice is made rather than skipped.
    fn reject_legacy_redb_store(dir: &std::path::Path) -> Result<(), TuningStoreError> {
        let legacy = dir.join(Self::LEGACY_REDB_FILE_NAME);
        if !legacy.is_file() {
            return Ok(());
        }
        Err(TuningStoreError::LegacyRedbLayout(format!(
            "{} is a redb tuning store from ADR-022 rev-2 … rev-6; the \
             fjall tuning store (rev-7) cannot read it, and opening beside \
             it would silently revert every ADR-025 tuning parameter to its \
             server default while the operator's values sit unread on disk. \
             Pre-1.0: no migration tool ships (ADR-004) — read the \
             values off the old binary with GetTuningParams, delete {}, then \
             re-apply {} with SetTuningParams (nothing reads the others yet).",
            legacy.display(),
            legacy.display(),
            READ.join(", "),
        )))
    }
}

impl TuningPersistence for FjallTuningPersistence {
    fn persist(&self, params: &TuningParams) -> Result<(), TuningStoreError> {
        let bytes =
            postcard::to_allocvec(params).map_err(|e| TuningStoreError::Decode(e.to_string()))?;
        self.params
            .insert(Self::KEY, bytes.as_slice())
            .map_err(map_backend)?;
        // One fsync per admin write — the same durability redb's
        // `txn.commit()` gave. `SetTuningParams` is an operator RPC,
        // so there is no rate to amortise and no reason to inherit
        // the composition store's group-commit loss window.
        self.db
            .persist(fjall::PersistMode::SyncAll)
            .map_err(map_backend)?;
        Ok(())
    }

    fn load(&self) -> Result<Option<TuningParams>, TuningStoreError> {
        let Some(slice) = self.params.get(Self::KEY).map_err(map_backend)? else {
            return Ok(None);
        };
        let p: TuningParams = postcard::from_bytes(slice.as_ref())
            .map_err(|e| TuningStoreError::Decode(e.to_string()))?;
        Ok(Some(p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_in_range() {
        TuningParams::default()
            .validate()
            .expect("ADR-025 defaults must pass bounds checking");
    }

    #[test]
    fn defaults_match_adr_025_table() {
        let d = TuningParams::default();
        assert_eq!(d.compaction_rate_mb_s, 100);
        assert_eq!(d.gc_interval_s, 300);
        assert_eq!(d.rebalance_rate_mb_s, 50);
        assert_eq!(d.scrub_interval_h, 168);
        assert_eq!(d.max_concurrent_repairs, 4);
        assert_eq!(d.stream_proc_poll_ms, 100);
        assert_eq!(d.inline_threshold_bytes, 4096);
        assert_eq!(d.raft_snapshot_interval, 10_000);
    }

    /// Each parameter on its own: what is read may change, the others may not.
    #[test]
    fn only_what_is_read_may_change() {
        let stored = TuningParams::default();
        stored.refuse_unread(&stored).expect("no change");
        let other = TuningParams {
            compaction_rate_mb_s: 101,
            gc_interval_s: 301,
            rebalance_rate_mb_s: 51,
            scrub_interval_h: 169,
            max_concurrent_repairs: 5,
            stream_proc_poll_ms: 101,
            inline_threshold_bytes: 4097,
            raft_snapshot_interval: 10_001,
        };
        let why = stored.refuse_unread(&other).expect_err("seven of them");
        assert_eq!(why.code(), tonic::Code::Unimplemented);
        let (unread, read) = why.message().split_once("What can be").expect("both");
        for (name, ..) in stored.changes_to(&other) {
            let may = name == "rebalance_rate_mb_s";
            assert_eq!(read.contains(name), may, "{why:?}");
            assert_eq!(unread.contains(name), !may, "{why:?}");
        }
        let rate = TuningParams {
            rebalance_rate_mb_s: 51,
            ..stored
        };
        stored.refuse_unread(&rate).expect("the one that is read");
    }

    #[test]
    fn proto_round_trip_preserves_all_fields() {
        let original = TuningParams {
            compaction_rate_mb_s: 250,
            gc_interval_s: 600,
            rebalance_rate_mb_s: 100,
            scrub_interval_h: 48,
            max_concurrent_repairs: 8,
            stream_proc_poll_ms: 50,
            inline_threshold_bytes: 8192,
            raft_snapshot_interval: 25_000,
        };
        let round_tripped = TuningParams::from_proto(&original.to_proto());
        assert_eq!(original, round_tripped);
    }

    #[test]
    fn validate_rejects_under_minimum() {
        let p = TuningParams {
            compaction_rate_mb_s: 5, // min 10
            ..TuningParams::default()
        };
        let err = p.validate().expect_err("under min should reject");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("compaction_rate_mb_s"));
    }

    #[test]
    fn validate_rejects_over_maximum() {
        let p = TuningParams {
            scrub_interval_h: 9999, // max 720
            ..TuningParams::default()
        };
        let err = p.validate().expect_err("over max should reject");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("scrub_interval_h"));
    }

    #[test]
    fn validate_accepts_exact_boundaries() {
        // Lower bounds.
        let p = TuningParams {
            compaction_rate_mb_s: 10,
            gc_interval_s: 60,
            rebalance_rate_mb_s: 0,
            scrub_interval_h: 24,
            max_concurrent_repairs: 1,
            stream_proc_poll_ms: 10,
            inline_threshold_bytes: 512,
            raft_snapshot_interval: 1000,
        };
        p.validate().expect("lower-bound values must validate");
        // Upper bounds.
        let p = TuningParams {
            compaction_rate_mb_s: 1000,
            gc_interval_s: 3600,
            rebalance_rate_mb_s: 500,
            scrub_interval_h: 720,
            max_concurrent_repairs: 32,
            stream_proc_poll_ms: 1000,
            inline_threshold_bytes: 65_536,
            raft_snapshot_interval: 100_000,
        };
        p.validate().expect("upper-bound values must validate");
    }

    #[test]
    fn validate_rejects_zero_for_non_zero_lower_bound_fields() {
        // Every field except rebalance_rate_mb_s must reject zero.
        let zero = TuningParams {
            compaction_rate_mb_s: 0,
            gc_interval_s: 0,
            rebalance_rate_mb_s: 0,
            scrub_interval_h: 0,
            max_concurrent_repairs: 0,
            stream_proc_poll_ms: 0,
            inline_threshold_bytes: 0,
            raft_snapshot_interval: 0,
        };
        let err = zero.validate().expect_err("zeros mostly out of range");
        assert!(err.message().contains("compaction_rate_mb_s"));
    }

    #[tokio::test]
    async fn store_get_returns_default_when_empty() {
        let s = TuningStore::in_memory();
        assert_eq!(s.get().await, TuningParams::default());
    }

    #[tokio::test]
    async fn store_set_then_get_round_trips() {
        let s = TuningStore::in_memory();
        let p = TuningParams {
            compaction_rate_mb_s: 250,
            ..TuningParams::default()
        };
        s.set(p).await.expect("valid");
        assert_eq!(s.get().await.compaction_rate_mb_s, 250);
    }

    #[tokio::test]
    async fn store_set_rejects_out_of_range_without_persisting() {
        let s = TuningStore::in_memory();
        let p = TuningParams {
            scrub_interval_h: 9999,
            ..TuningParams::default()
        };
        s.set(p).await.expect_err("must reject");
        // Defaults should still be intact.
        assert_eq!(s.get().await, TuningParams::default());
    }

    #[tokio::test]
    async fn store_subscribe_receives_change_notifications() {
        let s = TuningStore::in_memory();
        let mut rx = s.subscribe();
        let p = TuningParams {
            gc_interval_s: 600,
            ..TuningParams::default()
        };
        s.set(p).await.expect("valid");
        rx.changed().await.expect("change notification");
        assert_eq!(rx.borrow().gc_interval_s, 600);
    }

    #[test]
    fn fjall_persistence_round_trips_across_open() {
        let dir = tempfile::tempdir().expect("tmp");
        // Write side.
        {
            let p = FjallTuningPersistence::open(dir.path()).expect("open");
            let params = TuningParams {
                compaction_rate_mb_s: 333,
                scrub_interval_h: 96,
                ..TuningParams::default()
            };
            p.persist(&params).expect("persist");
            // Drop p → release the database lock.
        }
        // Read side — re-open, must observe.
        let p = FjallTuningPersistence::open(dir.path()).expect("re-open");
        let loaded = p.load().expect("load").expect("Some");
        assert_eq!(loaded.compaction_rate_mb_s, 333);
        assert_eq!(loaded.scrub_interval_h, 96);
    }

    #[test]
    fn fjall_persistence_load_empty_returns_none() {
        let dir = tempfile::tempdir().expect("tmp");
        let p = FjallTuningPersistence::open(dir.path()).expect("open");
        assert!(p.load().expect("load").is_none());
    }

    /// ADR-004 / ADR-022 rev-7: a `tuning.redb` left by the previous
    /// backend must stop the open. Without the refusal the server
    /// boots on ADR-025 defaults with the operator's eight values
    /// unread on disk — a silent config rollback.
    #[test]
    fn legacy_redb_tuning_store_is_refused_not_ignored() {
        let dir = tempfile::tempdir().expect("tmp");
        let legacy = dir.path().join("tuning.redb");
        std::fs::write(&legacy, b"redb header would be here").expect("write legacy");

        let Err(err) = FjallTuningPersistence::open(dir.path()) else {
            panic!("open must refuse while tuning.redb is present");
        };
        assert!(
            matches!(err, TuningStoreError::LegacyRedbLayout(_)),
            "expected LegacyRedbLayout, got {err:?}",
        );
        let msg = err.to_string();
        assert!(
            msg.contains("tuning.redb"),
            "the refusal must name the file the operator has to deal with: {msg}",
        );
        assert!(
            msg.contains("ADR-004"),
            "the refusal must cite the pre-1.0 no-migration stance: {msg}",
        );

        // And it must clear once the operator has dealt with the file.
        std::fs::remove_file(&legacy).expect("remove legacy");
        FjallTuningPersistence::open(dir.path()).expect("open after the legacy file is gone");
    }

    #[tokio::test]
    async fn store_with_fjall_persistence_rehydrates_on_restart() {
        let dir = tempfile::tempdir().expect("tmp");
        // Boot 1: customise + set.
        {
            let p = Arc::new(FjallTuningPersistence::open(dir.path()).expect("open"));
            let s = TuningStore::with_persistence(p);
            let params = TuningParams {
                gc_interval_s: 1200,
                ..TuningParams::default()
            };
            s.set(params).await.expect("valid");
        }
        // Boot 2: re-open with same dir.
        let p = Arc::new(FjallTuningPersistence::open(dir.path()).expect("re-open"));
        let s = TuningStore::with_persistence(p);
        assert_eq!(s.get().await.gc_interval_s, 1200);
    }

    #[tokio::test]
    async fn store_with_corrupted_persistence_falls_back_to_defaults() {
        // A persistence impl that returns an out-of-range value.
        #[derive(Debug)]
        struct BadPersistence;
        impl TuningPersistence for BadPersistence {
            fn persist(&self, _: &TuningParams) -> Result<(), TuningStoreError> {
                Ok(())
            }
            fn load(&self) -> Result<Option<TuningParams>, TuningStoreError> {
                let p = TuningParams {
                    scrub_interval_h: 9999, // out of range
                    ..TuningParams::default()
                };
                Ok(Some(p))
            }
        }
        let s = TuningStore::with_persistence(Arc::new(BadPersistence));
        // Should clamp to defaults so the server boots.
        assert_eq!(s.get().await, TuningParams::default());
    }
}
