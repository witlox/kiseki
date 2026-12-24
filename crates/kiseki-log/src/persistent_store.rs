//! Persistent shard store — wraps `MemShardStore` + one
//! `FjallLogStore` **per shard**.
//!
//! Every delta append is written to both the in-memory store (fast
//! reads) and the shard's own fjall database (durability). On startup,
//! reloads from fjall into memory. Per ADR-022 rev-2 (fjall successor
//! on the Raft log path; the same backend that backs the openraft
//! `RaftLogStorage` impl).
//!
//! ## On-disk layout
//!
//! ```text
//! <data_dir>/raft/log/shard-<uuid>/   ← one fjall database per shard
//! ```
//!
//! One database per shard, mirroring the existing per-concern layout
//! (`<data_dir>/raft/{log,audit,keymanager}` are already separate
//! databases) and the documented intent of
//! `kiseki-raft::fsync_coalescer` ("the coalescer is per-`FjallLogStore`
//! (per-shard)").
//!
//! **Why not one shared database.** `FjallLogStore::append` keys on
//! `index.to_be_bytes()` and `MemShardStore` numbers sequences *per
//! shard* from 1, so with a single shared database shard B's delta 1
//! overwrote shard A's delta 1. The loss was not one delta: `reload()`
//! reconstructs shards from the deltas it finds, so the clobbered shard
//! ceased to exist. Keying per shard removes the collision structurally
//! rather than detecting it.
//!
//! **Old data dirs.** A `<data_dir>/raft/log` written by the previous
//! single-database layout is refused at open with
//! [`LogError::StoreConstruction`] rather than silently ignored — see
//! [`PersistentShardStore::reject_legacy_layout`]. Pre-1.0: no migration
//! tool ships; operators wipe and re-replicate from peers (ADR-004).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use kiseki_common::ids::{NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_common::locks::LockOrDie;
use kiseki_raft::FjallLogStore;

use crate::delta::Delta;
use crate::error::LogError;
use crate::shard::{ShardConfig, ShardInfo, ShardState};
use crate::store::MemShardStore;
use crate::traits::{AppendDeltaRequest, LogOps, ReadDeltasRequest};

/// Meta key holding a shard's record inside its own database. The key
/// is unqualified because the database is already per-shard — the
/// directory name carries the shard id.
const SHARD_META_KEY: &str = "shard";

/// Per-shard database directory prefix, matching the naming the
/// clustered path already uses (`raft/shard-<uuid>`).
const SHARD_DIR_PREFIX: &str = "shard-";

/// Layout-marker file, written at the root of the Raft log directory.
///
/// This file is **ours**, deliberately not fjall's. Legacy detection
/// originally keyed on fjall's own database markers (`version`,
/// `keyspaces`), which are implementation details rather than a
/// contract: if fjall renamed them, detection would degrade silently
/// back to discarding every shard on disk — the one outcome this check
/// exists to prevent. The fjall-marker check is kept as a fallback for
/// directories written before this marker existed.
const LAYOUT_MARKER_FILE: &str = "kiseki-log-layout";

/// First whitespace-separated token of [`LAYOUT_MARKER_FILE`] —
/// identifies the file as this store's, not another tool's.
const LAYOUT_MARKER_MAGIC: &str = "kiseki-raft-log-layout";

/// Second token of [`LAYOUT_MARKER_FILE`]: the on-disk layout version
/// this binary writes, and the newest it can read.
///
/// A marker naming a **higher** version is refused, mirroring
/// `RECORD_SCHEMA_VERSION`'s "version > supported fails closed" — an
/// older binary against a newer data dir gets a clear surface instead
/// of a partial read.
///
/// * `1` — one fjall database per shard, at `shard-<uuid>/`.
const LOG_LAYOUT_VERSION: u32 = 1;

/// Opt-in pre-append check that `seq` is not already present in the
/// shard's log. Default **off**: with one database per shard a
/// sequence collision is structurally impossible, so this is an
/// assertion, not a safety net, and it costs a read on every append to
/// the hot single-node metadata path. Enable to catch a regression in
/// the per-shard keying.
const SEQUENCE_PRECHECK_ENV: &str = "KISEKI_LOG_SEQUENCE_PRECHECK";

fn sequence_precheck_from_env() -> bool {
    matches!(
        std::env::var(SEQUENCE_PRECHECK_ENV).as_deref(),
        Ok("1" | "true" | "on" | "yes")
    )
}

/// Durability knobs applied to **every** per-shard database. Held so
/// that a shard created after `open` gets the same configuration as the
/// ones restored by `reload` — a shard opened with the wrong mode would
/// have a silently different loss window.
#[derive(Clone, Debug, Default)]
struct ShardDbConfig {
    /// `open_eventual` → `PersistMode::Buffer` + periodic flusher.
    eventual: bool,
    /// #151/W6 barrier metrics, handed to every per-shard database so
    /// a shard created after `open` is measured too. `None` leaves
    /// the barrier unmeasured (the pre-2026-12-14 behaviour).
    log_metrics: Option<Arc<kiseki_raft::log_metrics::RaftLogMetrics>>,
}

impl ShardDbConfig {
    fn open(&self, path: &Path) -> Result<FjallLogStore, LogError> {
        let store = FjallLogStore::open(path)
            .map_err(|e| LogError::StoreConstruction(format!("{}: {e}", path.display())))?;
        let store = store.with_eventual_durability(self.eventual);
        Ok(match self.log_metrics.clone() {
            Some(m) => store.with_log_metrics(m),
            None => store,
        })
    }
}

/// Clonable flush handle over every per-shard database, including
/// shards created after the handle was taken. Mirrors the composition
/// and chunk stores' `*Flusher` handles — the runtime's periodic
/// Raft-log flush task needs an owned `'static` value, and there is no
/// longer a single `FjallLogStore` to clone.
#[derive(Clone)]
pub struct ShardLogFlusher {
    shards: Arc<Mutex<HashMap<ShardId, FjallLogStore>>>,
}

impl ShardLogFlusher {
    /// Drive the durability barrier on every per-shard database.
    /// Returns the first error encountered, after attempting all of
    /// them — one poisoned shard must not skip the others' fsync.
    ///
    /// # Errors
    /// The first underlying `FjallLogStore::flush` failure.
    pub fn flush(&self) -> std::io::Result<()> {
        let stores: Vec<FjallLogStore> = self
            .shards
            .lock()
            .lock_or_die("persistent_store.shards")
            .values()
            .cloned()
            .collect();
        let mut first_err = None;
        for store in stores {
            if let Err(e) = store.flush() {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        first_err.map_or(Ok(()), Err)
    }
}

/// Persistent shard store — in-memory + one fjall database per shard.
pub struct PersistentShardStore {
    mem: MemShardStore,
    /// Directory holding one `shard-<uuid>/` database per shard.
    root: PathBuf,
    /// Per-shard databases. `Arc` so [`Self::flusher`] can hand the
    /// runtime an owned handle that still sees shards created later.
    shards: Arc<Mutex<HashMap<ShardId, FjallLogStore>>>,
    db_config: ShardDbConfig,
    sequence_precheck: bool,
    /// Where an appended delta's inline payloads (small-object
    /// ciphertext, keyed by chunk id, ADR-030 §2) are written. The Raft
    /// store writes them in its state-machine apply; this store has no
    /// state machine, so [`LogOps::append_chunk_and_delta`] writes them
    /// here before the delta. `None` keeps the trait default, which
    /// drops them (GH #366).
    inline_payloads: Option<Arc<dyn kiseki_common::inline_store::InlineStore>>,
}

impl PersistentShardStore {
    /// Open or create a persistent store rooted at the given path.
    ///
    /// Each `<path>/shard-<uuid>/` subdirectory is opened, its shard
    /// metadata restored and its deltas replayed into the in-memory
    /// store.
    ///
    /// # Errors
    /// [`LogError::StoreConstruction`] if `path` holds a database in
    /// the previous single-database layout, or if a shard database
    /// cannot be opened.
    pub async fn open(path: &Path) -> Result<Self, LogError> {
        Self::open_with(
            path,
            ShardDbConfig {
                eventual: false,
                log_metrics: None,
            },
        )
        .await
    }

    /// Open in eventual-durability mode: writes commit with
    /// `PersistMode::Buffer` instead of `SyncAll`. Caller MUST
    /// drive a periodic flush task over [`Self::flusher`] (e.g. via
    /// the runtime's `KISEKI_RAFT_FLUSH_INTERVAL_MS` knob) to
    /// bound the loss window. Mirrors the composition store's
    /// eventual-durability mode — same R-3/EC-4+2 + scrub recovery
    /// contract.
    ///
    /// The mode is recorded on the store and applied to every
    /// per-shard database, including shards created after `open`.
    ///
    /// # Errors
    /// As [`Self::open`].
    pub async fn open_eventual(path: &Path) -> Result<Self, LogError> {
        Self::open_eventual_with_metrics(path, None).await
    }

    /// As [`Self::open_eventual`], but attaches the #151/W6 barrier
    /// metrics to every per-shard database. This is the mode the
    /// runtime uses when `KISEKI_RAFT_FLUSH_INTERVAL_MS` is set —
    /// i.e. exactly when a periodic barrier exists to be measured.
    ///
    /// # Errors
    /// As [`Self::open`].
    pub async fn open_eventual_with_metrics(
        path: &Path,
        log_metrics: Option<Arc<kiseki_raft::log_metrics::RaftLogMetrics>>,
    ) -> Result<Self, LogError> {
        Self::open_with(
            path,
            ShardDbConfig {
                eventual: true,
                log_metrics,
            },
        )
        .await
    }

    async fn open_with(path: &Path, db_config: ShardDbConfig) -> Result<Self, LogError> {
        Self::check_layout(path)?;
        std::fs::create_dir_all(path).map_err(LogError::Io)?;
        Self::write_layout_marker(path)?;
        let mut s = Self {
            mem: MemShardStore::new(),
            root: path.to_path_buf(),
            shards: Arc::new(Mutex::new(HashMap::new())),
            db_config,
            sequence_precheck: sequence_precheck_from_env(),
            inline_payloads: None,
        };
        s.reload().await?;
        Ok(s)
    }

    /// Force the [`SEQUENCE_PRECHECK_ENV`] guard on or off regardless of
    /// the environment. Lets a test exercise the guard without mutating
    /// process-global state shared with every other test in the binary.
    #[must_use]
    pub fn with_sequence_precheck(mut self, enabled: bool) -> Self {
        self.sequence_precheck = enabled;
        self
    }

    /// Write each appended delta's inline payloads to `store`, keyed by
    /// chunk id, before the delta is appended (GH #366).
    ///
    /// The gateway acks an inline-size S3 PUT with the ciphertext held
    /// only in its decrypt cache and in the append request; the durable
    /// copy is whatever the log store does with `inline_payloads`. The
    /// Raft store writes them on apply. Without this, a single node
    /// dropped them and every acknowledged small object was unreadable
    /// after a restart or once its cache entry expired.
    #[must_use]
    pub fn with_inline_payload_store(
        mut self,
        store: Arc<dyn kiseki_common::inline_store::InlineStore>,
    ) -> Self {
        self.inline_payloads = Some(store);
        self
    }

    /// Write `payloads` before the delta that references them, so an
    /// appended (and acknowledged) delta never names a payload that is
    /// not on disk. A crash between the two leaves an unreferenced
    /// payload, which is harmless; the reverse order would lose data.
    fn put_inline_payloads(
        &self,
        payloads: &[(kiseki_common::ids::ChunkId, Vec<u8>)],
    ) -> Result<(), LogError> {
        if payloads.is_empty() {
            return Ok(());
        }
        let Some(store) = self.inline_payloads.as_ref() else {
            return Ok(());
        };
        let items: Vec<(&[u8; 32], &[u8])> =
            payloads.iter().map(|(c, b)| (&c.0, b.as_slice())).collect();
        store.put_many(&items).map_err(LogError::Io)?;
        Ok(())
    }

    /// Path of the layout marker inside a log root.
    fn marker_path(root: &Path) -> PathBuf {
        root.join(LAYOUT_MARKER_FILE)
    }

    /// Decide whether `root` is a Raft log directory this binary can
    /// open. **The marker decides first**; fjall's own database markers
    /// are consulted only when no marker of ours is present.
    ///
    /// | State of `root` | Outcome |
    /// |---|---|
    /// | marker present, version ≤ [`LOG_LAYOUT_VERSION`] | proceed |
    /// | marker present, version > [`LOG_LAYOUT_VERSION`] | refuse — too new |
    /// | marker present, unparseable | refuse — unrecognised |
    /// | no marker, fjall database markers at root | refuse — pre-per-shard layout |
    /// | no marker, anything else (absent, empty, shard dirs) | proceed; marker is written |
    ///
    /// The last row is what lets a directory written between the
    /// per-shard change and this marker heal itself: it has no marker
    /// but is already the right layout, and the fjall-marker fallback
    /// correctly does not fire on it.
    fn check_layout(root: &Path) -> Result<(), LogError> {
        match std::fs::read_to_string(Self::marker_path(root)) {
            Ok(text) => Self::check_layout_marker(root, &text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::reject_legacy_layout(root),
            Err(e) => Err(LogError::StoreConstruction(format!(
                "cannot read the layout marker {}: {e}",
                Self::marker_path(root).display()
            ))),
        }
    }

    /// Parse and accept/refuse a marker's contents. The format is one
    /// line of exactly two whitespace-separated tokens:
    /// `kiseki-raft-log-layout <version>`. Anything else is refused
    /// rather than guessed at — we are about to write into this
    /// directory.
    fn check_layout_marker(root: &Path, text: &str) -> Result<(), LogError> {
        let mut tokens = text.split_whitespace();
        let magic = tokens.next();
        let version = tokens.next().map(str::parse::<u32>);
        let trailing = tokens.next();
        match (magic, version, trailing) {
            (Some(m), Some(Ok(v)), None) if m == LAYOUT_MARKER_MAGIC => {
                if v > LOG_LAYOUT_VERSION {
                    return Err(LogError::StoreConstruction(format!(
                        "{} names Raft log layout version {v}, which is too \
                         new for this binary (supported: {LOG_LAYOUT_VERSION}). \
                         Refusing rather than reading it partially — run a \
                         binary that understands layout {v}.",
                        Self::marker_path(root).display()
                    )));
                }
                Ok(())
            }
            _ => Err(LogError::StoreConstruction(format!(
                "{} holds an unrecognised layout marker ({:?}); expected \
                 \"{LAYOUT_MARKER_MAGIC} <version>\". Refusing rather than \
                 guessing the layout of a directory we are about to write to.",
                Self::marker_path(root).display(),
                text.trim(),
            ))),
        }
    }

    /// Write the layout marker if it is not already there. Called after
    /// `create_dir_all`, so a fresh root is marked from its first open
    /// and never looks like an unmarked directory again.
    ///
    /// `sync_all` because the marker is the thing that distinguishes
    /// "our layout" from "an old single database" on the next boot;
    /// losing it to a crash reintroduces exactly the ambiguity it
    /// removes. One fsync per store open.
    fn write_layout_marker(root: &Path) -> Result<(), LogError> {
        use std::io::Write;
        let path = Self::marker_path(root);
        if path.exists() {
            return Ok(());
        }
        let mut f = std::fs::File::create(&path).map_err(LogError::Io)?;
        writeln!(f, "{LAYOUT_MARKER_MAGIC} {LOG_LAYOUT_VERSION}").map_err(LogError::Io)?;
        f.sync_all().map_err(LogError::Io)?;
        Ok(())
    }

    /// Fallback for a log root carrying no marker of ours: refuse a
    /// data directory written by the previous layout, where `path` was
    /// itself one fjall database rather than a directory of per-shard
    /// databases.
    ///
    /// Without this check the old database's files sit under `path` as
    /// non-`shard-` entries, [`Self::reload`] skips them, and the node
    /// boots clean having silently discarded every shard and delta on
    /// disk — a data-loss mode worse than a refusal to start.
    ///
    /// Detection keys on fjall's own database markers (`version` file,
    /// `keyspaces` directory), which the per-shard layout only ever
    /// writes one level down. Those names are fjall implementation
    /// details, which is why [`LAYOUT_MARKER_FILE`] now decides first
    /// and this is only the fallback.
    fn reject_legacy_layout(path: &Path) -> Result<(), LogError> {
        if path.join("version").is_file() || path.join("keyspaces").is_dir() {
            return Err(LogError::StoreConstruction(format!(
                "{} is a single-database Raft log from the pre-per-shard \
                 layout; that layout clobbered shards whose sequence \
                 numbers collided and cannot be read safely. Pre-1.0: no \
                 migration tool ships (ADR-004) — wipe the directory and \
                 re-replicate from peers.",
                path.display()
            )));
        }
        Ok(())
    }

    /// Clonable flush handle over every per-shard database. The runtime
    /// uses this to register the periodic flusher when eventual
    /// durability is enabled, and to wire `fsync_pending()` so explicit
    /// `fsync(2)` calls flush the Raft log alongside the composition +
    /// chunk stores.
    #[must_use]
    pub fn flusher(&self) -> ShardLogFlusher {
        ShardLogFlusher {
            shards: Arc::clone(&self.shards),
        }
    }

    /// Borrow a clone of one shard's log database, if the shard has one.
    /// Replaces the old single-store `fjall()` accessor.
    #[must_use]
    pub fn shard_log(&self, shard_id: ShardId) -> Option<FjallLogStore> {
        self.shards
            .lock()
            .lock_or_die("persistent_store.shards")
            .get(&shard_id)
            .cloned()
    }

    /// Directory holding one shard's database. `shard-<uuid>` matches
    /// the naming the clustered path already uses for its per-shard
    /// databases (`raft/shard-<uuid>`, `raft/openraft_store.rs`).
    fn shard_dir(&self, shard_id: ShardId) -> PathBuf {
        self.root.join(format!("{SHARD_DIR_PREFIX}{}", shard_id.0))
    }

    /// Get the shard's database, opening (and creating) it on first use.
    fn shard_db(&self, shard_id: ShardId) -> Result<FjallLogStore, LogError> {
        {
            let shards = self.shards.lock().lock_or_die("persistent_store.shards");
            if let Some(store) = shards.get(&shard_id) {
                return Ok(store.clone());
            }
        }
        let store = self.db_config.open(&self.shard_dir(shard_id))?;
        let mut shards = self.shards.lock().lock_or_die("persistent_store.shards");
        // Another caller may have opened it while the lock was down;
        // keep the first handle so both see one database.
        Ok(shards.entry(shard_id).or_insert(store).clone())
    }

    /// Create a shard (delegates to in-memory store + persists metadata).
    pub fn create_shard(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        node_id: NodeId,
        config: ShardConfig,
    ) {
        self.mem.create_shard(shard_id, tenant_id, node_id, config);
        // Reads the record back out of `mem`, so `config` is moved
        // above rather than cloned.
        self.persist_shard_meta(shard_id);
    }

    /// Write the shard's current in-memory record to its own database.
    ///
    /// Shard existence must not depend on delta survival, so every
    /// mutation of shard metadata is persisted — not just creation.
    /// Best-effort: the `LogOps` setters return `()`, so a failure is
    /// logged loudly rather than returned.
    fn persist_shard_meta(&self, shard_id: ShardId) {
        let Some(info) = self.mem.shard_info(shard_id) else {
            tracing::warn!(?shard_id, "no in-memory shard to persist metadata for");
            return;
        };
        let store = match self.shard_db(shard_id) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(?shard_id, error = %e, "cannot open shard log database");
                return;
            }
        };
        if let Err(e) = store.set_meta(SHARD_META_KEY, &ShardMeta::from_info(&info)) {
            tracing::error!(
                ?shard_id,
                error = %e,
                "shard metadata not persisted — the shard will not survive a \
                 restart unless it has deltas"
            );
        }
    }

    /// Reload all data from the persistent store into the in-memory
    /// store.
    ///
    /// Enumerates `<root>/shard-<uuid>/` directories, restores each
    /// shard from its persisted [`ShardMeta`] record, then replays that
    /// shard's deltas on top. A shard with zero deltas is restored from
    /// metadata alone.
    async fn reload(&mut self) -> Result<(), LogError> {
        let mut dirs: Vec<(ShardId, PathBuf)> = Vec::new();
        for entry in std::fs::read_dir(&self.root).map_err(LogError::Io)? {
            let entry = entry.map_err(LogError::Io)?;
            if !entry.file_type().map_err(LogError::Io)?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let parsed = name
                .strip_prefix(SHARD_DIR_PREFIX)
                .and_then(|id| uuid::Uuid::parse_str(id).ok());
            if let Some(id) = parsed {
                dirs.push((ShardId(id), entry.path()));
            } else {
                tracing::warn!(
                    dir = name,
                    "ignoring non-shard directory under the Raft log root"
                );
            }
        }
        // Deterministic restore order — the replay below is per shard,
        // but a stable order keeps logs and failures reproducible.
        dirs.sort_by_key(|(id, _)| id.0);

        let mut restored = 0usize;
        let mut replayed = 0usize;
        for (shard_id, path) in dirs {
            let store = self.db_config.open(&path)?;
            let deltas = store.range::<PersistedDelta>(1, u64::MAX)?;
            let meta = match store.get_meta::<ShardMeta>(SHARD_META_KEY) {
                Ok(meta) => meta,
                Err(e) => {
                    tracing::warn!(?shard_id, error = %e, "unreadable shard metadata record");
                    None
                }
            };

            // Create the shard before replaying, from metadata when we
            // have it and from the first delta otherwise (a database
            // written before metadata was read back on reload).
            let created = if let Some(ref meta) = meta {
                self.mem.create_shard(
                    shard_id,
                    OrgId(uuid::Uuid::from_bytes(meta.tenant_id_bytes)),
                    NodeId(meta.node_id),
                    meta.config(),
                );
                true
            } else if let Some((_, first)) = deltas.first() {
                self.mem.create_shard(
                    shard_id,
                    OrgId(uuid::Uuid::from_bytes(first.tenant_id_bytes)),
                    NodeId(1),
                    ShardConfig::default(),
                );
                true
            } else {
                tracing::warn!(
                    ?shard_id,
                    "shard database has neither metadata nor deltas — skipped"
                );
                false
            };

            if created {
                restored += 1;
                // Replay under the default full key range: every delta
                // here was in range when it was accepted, and a range
                // narrowed by a later split would reject its own
                // history. Range / config / state are applied after.
                replayed += self.replay(shard_id, deltas).await;
                if let Some(meta) = meta {
                    self.mem
                        .update_shard_range(shard_id, meta.range_start, meta.range_end);
                    self.mem.set_shard_config(shard_id, meta.config());
                    // State last: a Maintenance or Retiring shard
                    // rejects the appends the replay above performs.
                    if let Some(state) = ShardState::from_u8(meta.state) {
                        self.mem.set_shard_state(shard_id, state);
                    } else {
                        tracing::warn!(
                            ?shard_id,
                            state = meta.state,
                            "unknown persisted shard state — left Healthy"
                        );
                    }
                }
            }
            self.shards
                .lock()
                .lock_or_die("persistent_store.shards")
                .insert(shard_id, store);
        }
        tracing::info!(
            shard_count = restored,
            delta_count = replayed,
            "shards restored from persistent log store"
        );
        Ok(())
    }

    /// Replay one shard's persisted deltas into the in-memory store.
    /// Returns the number applied.
    async fn replay(&self, shard_id: ShardId, deltas: Vec<(u64, PersistedDelta)>) -> usize {
        use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};

        let mut applied = 0usize;
        for (seq, delta) in deltas {
            let operation = match delta.operation {
                0 => crate::delta::OperationType::Create,
                1 => crate::delta::OperationType::Update,
                2 => crate::delta::OperationType::Delete,
                3 => crate::delta::OperationType::Rename,
                4 => crate::delta::OperationType::SetAttribute,
                5 => crate::delta::OperationType::Finalize,
                6 => crate::delta::OperationType::NamespaceCreate,
                _ => crate::delta::OperationType::MigrateChunkLocations,
            };
            let timestamp = DeltaTimestamp {
                hlc: HybridLogicalClock {
                    physical_ms: delta.hlc_physical_ms,
                    logical: delta.hlc_logical,
                    node_id: NodeId(delta.hlc_node_id),
                },
                wall: WallTime {
                    millis_since_epoch: delta.wall_millis,
                    timezone: delta.wall_timezone.clone(),
                },
                quality: match delta.clock_quality {
                    1 => ClockQuality::Ptp,
                    2 => ClockQuality::Gps,
                    3 => ClockQuality::Unsync,
                    _ => ClockQuality::Ntp,
                },
            };
            match self
                .mem
                .append_delta(AppendDeltaRequest {
                    shard_id,
                    tenant_id: OrgId(uuid::Uuid::from_bytes(delta.tenant_id_bytes)),
                    operation,
                    timestamp,
                    hashed_key: delta.hashed_key,
                    chunk_refs: delta.chunk_refs,
                    payload: delta.payload,
                    has_inline_data: delta.has_inline_data,
                })
                .await
            {
                Ok(_) => applied += 1,
                Err(e) => tracing::warn!(
                    ?shard_id,
                    seq,
                    error = %e,
                    "persisted delta not replayed into the in-memory store"
                ),
            }
        }
        applied
    }
}

/// Persisted shard record — a serializable mirror of [`ShardInfo`],
/// held in the shard's own `raft_meta` keyspace under
/// [`SHARD_META_KEY`]. Mirrors rather than wraps `ShardInfo` for the
/// same reason [`PersistedDelta`] does: the domain types are not
/// `Serialize`, and a mirror keeps the wire shape explicit.
#[derive(serde::Serialize, serde::Deserialize)]
struct ShardMeta {
    shard_id_bytes: [u8; 16],
    tenant_id_bytes: [u8; 16],
    node_id: u64,
    // Shard record (step 2) — shard existence must not depend on
    // delta survival, so the full record is persisted, not just ids.
    #[serde(default)]
    range_start: [u8; 32],
    #[serde(default = "range_end_default")]
    range_end: [u8; 32],
    /// `ShardState::as_u8` — stable byte codes.
    #[serde(default)]
    state: u8,
    #[serde(default)]
    max_delta_count: u64,
    #[serde(default)]
    max_byte_size: u64,
    #[serde(default)]
    inline_threshold_bytes: u64,
    #[serde(default)]
    inline_floor_bytes: u64,
    #[serde(default)]
    inline_ceiling_bytes: u64,
}

fn range_end_default() -> [u8; 32] {
    [0xff; 32]
}

impl ShardMeta {
    fn from_info(info: &ShardInfo) -> Self {
        Self {
            shard_id_bytes: *info.shard_id.0.as_bytes(),
            tenant_id_bytes: *info.tenant_id.0.as_bytes(),
            node_id: info.leader.unwrap_or(NodeId(1)).0,
            range_start: info.range_start,
            range_end: info.range_end,
            state: info.state.as_u8(),
            max_delta_count: info.config.max_delta_count,
            max_byte_size: info.config.max_byte_size,
            inline_threshold_bytes: info.config.inline_threshold_bytes,
            inline_floor_bytes: info.config.inline_floor_bytes,
            inline_ceiling_bytes: info.config.inline_ceiling_bytes,
        }
    }

    fn config(&self) -> ShardConfig {
        ShardConfig {
            max_delta_count: self.max_delta_count,
            max_byte_size: self.max_byte_size,
            inline_threshold_bytes: self.inline_threshold_bytes,
            inline_floor_bytes: self.inline_floor_bytes,
            inline_ceiling_bytes: self.inline_ceiling_bytes,
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedDelta {
    shard_id_bytes: [u8; 16],
    tenant_id_bytes: [u8; 16],
    operation: u8,
    hashed_key: [u8; 32],
    payload: Vec<u8>,
    has_inline_data: bool,
    // Timestamp fields (added for timestamp fidelity across restart).
    hlc_physical_ms: u64,
    hlc_logical: u32,
    hlc_node_id: u64,
    wall_millis: u64,
    wall_timezone: String,
    clock_quality: u8,
    /// The delta's chunk references, each with its wrapped object
    /// secret (ADR-003 Rev 2). Missing until GH #366: every reloaded
    /// delta came back with none, so the hydrator installed a replayed
    /// Create as an object with no chunks. Adding the field changes
    /// the postcard layout; a record written before it no longer
    /// decodes and the store refuses to open, which is the #332
    /// cutover rule (pre-cutover data is wiped and refused).
    chunk_refs: Vec<kiseki_common::ids::ChunkRef>,
}

#[async_trait::async_trait]
impl LogOps for PersistentShardStore {
    /// ADR-047: single-node `PersistentShardStore` has no peers and no
    /// per-shard `IntentStore` — `min_acks = 1` is satisfied by appending
    /// the intent's delta locally. Single-node decoupled-ack collapses
    /// to a synchronous append (there is nothing to decouple against).
    async fn put_intent_and_fan(
        &self,
        _shard_id: ShardId,
        intent: crate::intent::WriteIntent,
    ) -> Result<(), LogError> {
        self.append_chunk_and_delta(intent.append).await.map(|_| ())
    }

    /// This store appends before it answers, so nothing is open afterwards.
    async fn settled_at(
        &self,
        shard_id: ShardId,
        _seq: crate::intent::PerspectiveSeq,
    ) -> Result<Option<SequenceNumber>, LogError> {
        Ok(Some(self.shard_health(shard_id).await?.tip))
    }

    async fn append_chunk_and_delta(
        &self,
        req: crate::traits::AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        self.put_inline_payloads(&req.inline_payloads)?;
        self.append_delta(req.delta).await
    }

    async fn append_chunk_and_delta_with_forwarding(
        &self,
        req: crate::traits::AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        self.put_inline_payloads(&req.inline_payloads)?;
        self.append_delta_with_forwarding(req.delta).await
    }

    async fn append_delta(&self, req: AppendDeltaRequest) -> Result<SequenceNumber, LogError> {
        // Write to in-memory first (assigns sequence number).
        let seq = self.mem.append_delta(req.clone()).await?;

        // Persist the full request for reload-on-restart.
        let persisted = PersistedDelta {
            shard_id_bytes: *req.shard_id.0.as_bytes(),
            tenant_id_bytes: *req.tenant_id.0.as_bytes(),
            operation: match req.operation {
                crate::delta::OperationType::Create => 0,
                crate::delta::OperationType::Update => 1,
                crate::delta::OperationType::Delete => 2,
                crate::delta::OperationType::Rename => 3,
                crate::delta::OperationType::SetAttribute => 4,
                crate::delta::OperationType::Finalize => 5,
                crate::delta::OperationType::NamespaceCreate => 6,
                crate::delta::OperationType::MigrateChunkLocations => 7,
            },
            hashed_key: req.hashed_key,
            payload: req.payload,
            has_inline_data: req.has_inline_data,
            hlc_physical_ms: req.timestamp.hlc.physical_ms,
            hlc_logical: req.timestamp.hlc.logical,
            hlc_node_id: req.timestamp.hlc.node_id.0,
            wall_millis: req.timestamp.wall.millis_since_epoch,
            wall_timezone: req.timestamp.wall.timezone.clone(),
            clock_quality: match req.timestamp.quality {
                kiseki_common::time::ClockQuality::Ntp => 0,
                kiseki_common::time::ClockQuality::Ptp => 1,
                kiseki_common::time::ClockQuality::Gps => 2,
                kiseki_common::time::ClockQuality::Unsync => 3,
            },
            chunk_refs: req.chunk_refs,
        };
        // I-L2 (durable before ack): this was `let _ = …`, so a backing-store
        // write that failed was still acked as a durable success. Nothing
        // downstream re-checks it — `flush`/`fsync_pending` only persist what
        // already reached the store, and `read_deltas` is served from the
        // in-memory mirror — so the loss stayed invisible until a restart.
        //
        // Residual: the in-memory mirror has already applied the delta at
        // this point, so on failure the mirror is one delta ahead of the
        // durable log. That is the same state a crash between apply and
        // fsync leaves behind, and `reload()` drops it; refusing the ack is
        // strictly better than acking a write the log never took. A proper
        // rollback (or durable-first ordering) needs a sequence-reservation
        // seam on `MemShardStore` and is an architect call, not a local one.
        let store = self.shard_db(req.shard_id)?;

        // Opt-in assertion that per-shard keying holds. Off by default:
        // one database per shard makes a collision structurally
        // impossible, so this only catches a regression in that keying
        // and costs a read on every append otherwise.
        //
        // `SequenceNumber::BUFFERED` is exempt: it is the split-cutover
        // sentinel (`u64::MAX`), not a sequence, and two buffered writes
        // to the same shard legitimately share it.
        if self.sequence_precheck
            && seq != SequenceNumber::BUFFERED
            && store.get::<PersistedDelta>(seq.0)?.is_some()
        {
            tracing::error!(
                shard_id = ?req.shard_id,
                seq = seq.0,
                "sequence already present in this shard's log — per-shard \
                 keying has regressed; refusing the write rather than \
                 overwriting the existing delta"
            );
            return Err(LogError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!(
                    "shard {:?} already has a delta at sequence {} — \
                     refusing to overwrite ({SEQUENCE_PRECHECK_ENV})",
                    req.shard_id, seq.0
                ),
            )));
        }

        store.append(seq.0, &persisted).map_err(LogError::Io)?;

        Ok(seq)
    }

    async fn read_deltas(&self, req: ReadDeltasRequest) -> Result<Vec<Delta>, LogError> {
        self.mem.read_deltas(req).await
    }

    async fn shard_health(&self, shard_id: ShardId) -> Result<ShardInfo, LogError> {
        self.mem.shard_health(shard_id).await
    }

    async fn set_maintenance(&self, shard_id: ShardId, enabled: bool) -> Result<(), LogError> {
        self.mem.set_maintenance(shard_id, enabled).await
    }

    async fn truncate_log(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        self.mem.truncate_log(shard_id).await
    }

    async fn gc_boundary(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        self.mem.gc_boundary(shard_id).await
    }

    /// Delegate to the inner mem store so a node-local position
    /// report reaches the real watermark machinery (the trait default
    /// would silently drop it).
    fn report_consumer_position(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) {
        self.mem
            .report_consumer_position(shard_id, consumer, position);
    }

    async fn compact_shard(&self, shard_id: ShardId) -> Result<u64, LogError> {
        self.mem.compact_shard(shard_id).await
    }

    fn create_shard(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        node_id: NodeId,
        config: ShardConfig,
    ) {
        // Delegate to inherent method (persists metadata to the
        // backing fjall store).
        Self::create_shard(self, shard_id, tenant_id, node_id, config);
    }

    // The three setters below persist the updated record as well as
    // mutating memory: a restart that restored a stale range, state or
    // config would be a silent divergence from the shard the cluster
    // believes it has.
    fn update_shard_range(&self, shard_id: ShardId, range_start: [u8; 32], range_end: [u8; 32]) {
        self.mem
            .update_shard_range(shard_id, range_start, range_end);
        self.persist_shard_meta(shard_id);
    }

    fn set_shard_state(&self, shard_id: ShardId, state: ShardState) {
        self.mem.set_shard_state(shard_id, state);
        self.persist_shard_meta(shard_id);
    }

    fn set_shard_config(&self, shard_id: ShardId, config: ShardConfig) {
        self.mem.set_shard_config(shard_id, config);
        self.persist_shard_meta(shard_id);
    }

    async fn register_consumer(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        self.mem.register_consumer(shard_id, consumer, position)
    }

    async fn advance_watermark(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        self.mem.advance_watermark(shard_id, consumer, position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delta::OperationType;
    use kiseki_common::ids::NodeId;
    use kiseki_common::time::*;

    fn test_shard() -> ShardId {
        ShardId(uuid::Uuid::from_u128(1))
    }
    fn test_tenant() -> OrgId {
        OrgId(uuid::Uuid::from_u128(100))
    }
    fn test_timestamp() -> DeltaTimestamp {
        DeltaTimestamp {
            hlc: HybridLogicalClock {
                physical_ms: 1000,
                logical: 0,
                node_id: NodeId(1),
            },
            wall: WallTime {
                millis_since_epoch: 1000,
                timezone: "UTC".into(),
            },
            quality: ClockQuality::Ntp,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn append_and_read() {
        let dir = tempfile::tempdir().unwrap();
        let store = PersistentShardStore::open(&dir.path().join("log"))
            .await
            .unwrap();
        store.create_shard(
            test_shard(),
            test_tenant(),
            NodeId(1),
            ShardConfig::default(),
        );

        let seq = store
            .append_delta(AppendDeltaRequest {
                shard_id: test_shard(),
                tenant_id: test_tenant(),
                operation: OperationType::Create,
                timestamp: test_timestamp(),
                hashed_key: [0x42; 32],
                chunk_refs: vec![],
                payload: b"test payload".to_vec(),
                has_inline_data: true,
            })
            .await
            .unwrap();

        assert_eq!(seq, SequenceNumber(1));
        // What a read must have applied covers the acknowledged write.
        assert_eq!(store.read_barrier(test_shard()).await.unwrap(), seq);
        assert_eq!(store.read_index(test_shard()).await.unwrap(), seq);

        let deltas = store
            .read_deltas(ReadDeltasRequest {
                shard_id: test_shard(),
                from: SequenceNumber(1),
                to: SequenceNumber(1),
            })
            .await
            .unwrap();

        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].header.sequence, SequenceNumber(1));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn records_persist_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("persist");

        // Write data.
        {
            let store = PersistentShardStore::open(&path).await.unwrap();
            store.create_shard(
                test_shard(),
                test_tenant(),
                NodeId(1),
                ShardConfig::default(),
            );
            store
                .append_delta(AppendDeltaRequest {
                    shard_id: test_shard(),
                    tenant_id: test_tenant(),
                    operation: OperationType::Create,
                    timestamp: test_timestamp(),
                    hashed_key: [0x01; 32],
                    chunk_refs: vec![],
                    payload: b"persisted".to_vec(),
                    has_inline_data: false,
                })
                .await
                .unwrap();
        }

        // Reopen — reload should restore the delta into in-memory store.
        {
            let store = PersistentShardStore::open(&path).await.unwrap();
            let deltas = store
                .read_deltas(ReadDeltasRequest {
                    shard_id: test_shard(),
                    from: SequenceNumber(1),
                    to: SequenceNumber(1),
                })
                .await
                .unwrap();
            assert_eq!(deltas.len(), 1, "delta should survive reopen via reload");
            assert_eq!(deltas[0].payload.ciphertext, b"persisted");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn timestamps_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ts");

        let ts = DeltaTimestamp {
            hlc: HybridLogicalClock {
                physical_ms: 1_718_000_000_000,
                logical: 42,
                node_id: NodeId(7),
            },
            wall: WallTime {
                millis_since_epoch: 1_718_000_000_000,
                timezone: "Europe/Zurich".into(),
            },
            quality: ClockQuality::Ptp,
        };

        // Write delta with specific timestamp.
        {
            let store = PersistentShardStore::open(&path).await.unwrap();
            store.create_shard(
                test_shard(),
                test_tenant(),
                NodeId(7),
                ShardConfig::default(),
            );
            store
                .append_delta(AppendDeltaRequest {
                    shard_id: test_shard(),
                    tenant_id: test_tenant(),
                    operation: OperationType::Create,
                    timestamp: ts.clone(),
                    hashed_key: [0xAA; 32],
                    chunk_refs: vec![],
                    payload: b"timestamped".to_vec(),
                    has_inline_data: false,
                })
                .await
                .unwrap();
        }

        // Reopen and verify timestamp fidelity.
        {
            let store = PersistentShardStore::open(&path).await.unwrap();
            let deltas = store
                .read_deltas(ReadDeltasRequest {
                    shard_id: test_shard(),
                    from: SequenceNumber(1),
                    to: SequenceNumber(1),
                })
                .await
                .unwrap();

            assert_eq!(deltas.len(), 1);
            let d = &deltas[0];
            assert_eq!(d.header.timestamp.hlc.physical_ms, 1_718_000_000_000);
            assert_eq!(d.header.timestamp.hlc.logical, 42);
            assert_eq!(d.header.timestamp.hlc.node_id, NodeId(7));
            assert_eq!(
                d.header.timestamp.wall.millis_since_epoch,
                1_718_000_000_000
            );
            assert_eq!(d.header.timestamp.wall.timezone, "Europe/Zurich");
            assert_eq!(d.header.timestamp.quality, ClockQuality::Ptp);
        }
    }

    /// GH #366: a delta's chunk references survive a restart. The
    /// composition hydrator builds a composition's chunk list from
    /// `header.chunk_refs`, and each ref carries the wrapped object
    /// secret the read needs (ADR-003 Rev 2). Reloaded with empty refs,
    /// a Create the hydrator had not applied before shutdown installs
    /// an object of the right size with no chunks: an acknowledged
    /// object that reads back as zero bytes.
    #[tokio::test(flavor = "multi_thread")]
    async fn chunk_refs_survive_restart() {
        use kiseki_common::ids::{ChunkId, ChunkRef};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refs");
        let refs = vec![
            ChunkRef::new(ChunkId([0x11; 32]), vec![1, 2, 3]),
            ChunkRef::new(ChunkId([0x22; 32]), vec![4, 5]),
        ];
        {
            let store = PersistentShardStore::open(&path).await.unwrap();
            store.create_shard(
                test_shard(),
                test_tenant(),
                NodeId(1),
                ShardConfig::default(),
            );
            store
                .append_delta(AppendDeltaRequest {
                    shard_id: test_shard(),
                    tenant_id: test_tenant(),
                    operation: OperationType::Create,
                    timestamp: test_timestamp(),
                    hashed_key: [0xAB; 32],
                    chunk_refs: refs.clone(),
                    payload: b"create".to_vec(),
                    has_inline_data: false,
                })
                .await
                .unwrap();
        }
        let store = PersistentShardStore::open(&path).await.unwrap();
        let deltas = store
            .read_deltas(ReadDeltasRequest {
                shard_id: test_shard(),
                from: SequenceNumber(1),
                to: SequenceNumber(1),
            })
            .await
            .unwrap();
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].header.chunk_refs, refs);
    }

    /// GH #366: with no Raft state machine to apply them, this store
    /// writes a delta's inline payloads itself, before the delta.
    #[tokio::test(flavor = "multi_thread")]
    async fn inline_payloads_are_written_before_the_delta() {
        use kiseki_common::ids::ChunkId;
        use kiseki_common::inline_store::InlineStore;

        #[derive(Default)]
        struct Recording(std::sync::Mutex<HashMap<[u8; 32], Vec<u8>>>);
        impl InlineStore for Recording {
            fn put(&self, key: &[u8; 32], data: &[u8]) -> std::io::Result<bool> {
                self.0.lock().unwrap().insert(*key, data.to_vec());
                Ok(true)
            }
            fn get(&self, key: &[u8; 32]) -> std::io::Result<Option<Vec<u8>>> {
                Ok(self.0.lock().unwrap().get(key).cloned())
            }
            fn delete(&self, key: &[u8; 32]) -> std::io::Result<bool> {
                Ok(self.0.lock().unwrap().remove(key).is_some())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let inline = Arc::new(Recording::default());
        let store = PersistentShardStore::open(&dir.path().join("inline"))
            .await
            .unwrap()
            .with_inline_payload_store(Arc::clone(&inline) as Arc<dyn InlineStore>);
        store.create_shard(
            test_shard(),
            test_tenant(),
            NodeId(1),
            ShardConfig::default(),
        );
        let chunk = ChunkId([0x33; 32]);
        store
            .append_chunk_and_delta(crate::traits::AppendChunkAndDeltaRequest {
                delta: AppendDeltaRequest {
                    shard_id: test_shard(),
                    tenant_id: test_tenant(),
                    operation: OperationType::Create,
                    timestamp: test_timestamp(),
                    hashed_key: [0xCD; 32],
                    chunk_refs: vec![],
                    payload: b"create".to_vec(),
                    has_inline_data: true,
                },
                new_chunks: vec![],
                inline_payloads: vec![(chunk, b"sealed-envelope".to_vec())],
            })
            .await
            .unwrap();
        assert_eq!(
            inline.get(&chunk.0).unwrap().as_deref(),
            Some(&b"sealed-envelope"[..]),
            "the inline payload must be on the inline store once the append returns",
        );
    }

    /// Step 2 — the whole shard record survives, not just its id.
    /// A restart that restored a stale range, config or state would
    /// diverge silently from the shard the cluster believes it has.
    #[tokio::test(flavor = "multi_thread")]
    async fn shard_record_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record");
        let config = ShardConfig {
            max_delta_count: 77,
            max_byte_size: 1234,
            inline_threshold_bytes: 2048,
            inline_floor_bytes: 64,
            inline_ceiling_bytes: 8192,
        };

        {
            let store = PersistentShardStore::open(&path).await.unwrap();
            store.create_shard(test_shard(), test_tenant(), NodeId(9), config.clone());
            store.update_shard_range(test_shard(), [0x10; 32], [0x90; 32]);
            store.set_shard_config(test_shard(), config.clone());
            store.set_shard_state(test_shard(), ShardState::Maintenance);
        }

        {
            let store = PersistentShardStore::open(&path).await.unwrap();
            let info = store
                .shard_health(test_shard())
                .await
                .expect("shard must survive restart");
            assert_eq!(info.tenant_id, test_tenant());
            assert_eq!(info.leader, Some(NodeId(9)), "leader node");
            assert_eq!(info.range_start, [0x10; 32], "range_start");
            assert_eq!(info.range_end, [0x90; 32], "range_end");
            assert_eq!(info.config, config, "ShardConfig");
            assert_eq!(info.state, ShardState::Maintenance, "ShardState");
        }
    }

    /// `open_eventual`'s periodic-flush contract needs a barrier that
    /// reaches **every** per-shard database, including shards created
    /// after open — there is no longer one `FjallLogStore` to clone.
    ///
    /// Scope: this pins the flush handle's coverage. It does NOT prove
    /// the `PersistMode::Buffer` mode itself reached the shard store —
    /// `FjallLogStore` exposes no durability-mode getter, and a
    /// `SyncAll` store would satisfy this assertion too. The mode
    /// reaches each store by construction: `ShardDbConfig::open` is the
    /// only place a per-shard database is opened.
    #[tokio::test(flavor = "multi_thread")]
    async fn flush_handle_covers_a_shard_created_after_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("eventual");

        {
            let store = PersistentShardStore::open_eventual(&path).await.unwrap();
            // Created AFTER open — this is the shard that would miss
            // the configuration if it were only applied during reload.
            store.create_shard(
                test_shard(),
                test_tenant(),
                NodeId(1),
                ShardConfig::default(),
            );
            store
                .append_delta(AppendDeltaRequest {
                    shard_id: test_shard(),
                    tenant_id: test_tenant(),
                    operation: OperationType::Create,
                    timestamp: test_timestamp(),
                    hashed_key: [0x07; 32],
                    chunk_refs: vec![],
                    payload: b"eventual".to_vec(),
                    has_inline_data: false,
                })
                .await
                .unwrap();
            store.flusher().flush().expect(
                "flush handle must cover the \
                 shard database created after open",
            );
        }

        {
            let store = PersistentShardStore::open_eventual(&path).await.unwrap();
            let deltas = store
                .read_deltas(ReadDeltasRequest {
                    shard_id: test_shard(),
                    from: SequenceNumber(1),
                    to: SequenceNumber(1),
                })
                .await
                .unwrap();
            assert_eq!(deltas.len(), 1);
            assert_eq!(deltas[0].payload.ciphertext, b"eventual");
        }
    }

    /// An old `<data_dir>/raft/log` written by the single-database
    /// layout must be refused loudly. Silently ignoring it would boot a
    /// clean node that has discarded every shard and delta on disk —
    /// a worse data-loss mode than a refusal to start.
    #[tokio::test(flavor = "multi_thread")]
    async fn legacy_single_database_layout_is_refused_loudly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy");

        // Write the old layout: the log root IS one fjall database.
        {
            let legacy = kiseki_raft::FjallLogStore::open(&path).unwrap();
            legacy.append(1u64, &b"old-delta".to_vec()).unwrap();
        }

        match PersistentShardStore::open(&path).await {
            Err(LogError::StoreConstruction(msg)) => assert!(
                msg.contains("pre-per-shard"),
                "refusal must name the cause, got: {msg}"
            ),
            Err(other) => panic!("expected StoreConstruction, got {other:?}"),
            Ok(_) => panic!(
                "a pre-per-shard log directory was accepted — the node would \
                 boot having silently discarded every shard and delta on disk"
            ),
        }
    }

    /// A fresh log root gets our own layout marker, with the exact
    /// bytes the on-disk contract names. Legacy detection must not
    /// depend on fjall's internal file names: a rename there would
    /// degrade silently back to discarding every shard on disk.
    #[tokio::test(flavor = "multi_thread")]
    async fn layout_marker_is_written_for_a_fresh_log_root() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh");

        PersistentShardStore::open(&path).await.unwrap();

        let marker = std::fs::read_to_string(path.join(LAYOUT_MARKER_FILE))
            .expect("a fresh log root must carry our own layout marker");
        assert_eq!(
            marker, "kiseki-raft-log-layout 1\n",
            "marker contents are an on-disk contract — changing them is a \
             layout-version bump, not an edit"
        );

        // Reopening a marked directory is the ordinary case.
        PersistentShardStore::open(&path)
            .await
            .expect("a marked log root must reopen");
    }

    /// A marker naming a layout version this binary does not know must
    /// refuse loudly — same rule as `RECORD_SCHEMA_VERSION`'s
    /// "version > supported fails closed". An older binary against a
    /// newer data dir gets a clear surface, not a partial read.
    #[tokio::test(flavor = "multi_thread")]
    async fn layout_marker_from_a_future_version_is_refused_loudly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("future");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join(LAYOUT_MARKER_FILE),
            format!("{LAYOUT_MARKER_MAGIC} {}\n", LOG_LAYOUT_VERSION + 1),
        )
        .unwrap();

        match PersistentShardStore::open(&path).await {
            Err(LogError::StoreConstruction(msg)) => {
                assert!(
                    msg.contains("too new"),
                    "refusal must say the layout is too new, got: {msg}"
                );
                assert!(
                    msg.contains(&(LOG_LAYOUT_VERSION + 1).to_string()),
                    "refusal must name the version found, got: {msg}"
                );
            }
            Err(other) => panic!("expected StoreConstruction, got {other:?}"),
            Ok(_) => panic!(
                "a log directory written by a NEWER layout was accepted — \
                 this binary would read it partially"
            ),
        }
    }

    /// A marker we cannot parse is refused too. Proceeding would mean
    /// guessing the layout of a directory we are about to write into.
    #[tokio::test(flavor = "multi_thread")]
    async fn layout_marker_that_cannot_be_parsed_is_refused_loudly() {
        for (case, contents) in [
            ("wrong magic", "some-other-tool 1\n".to_string()),
            ("no version", format!("{LAYOUT_MARKER_MAGIC}\n")),
            (
                "version not a number",
                format!("{LAYOUT_MARKER_MAGIC} one\n"),
            ),
            ("trailing junk", format!("{LAYOUT_MARKER_MAGIC} 1 extra\n")),
            ("empty", String::new()),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("bad");
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join(LAYOUT_MARKER_FILE), &contents).unwrap();

            match PersistentShardStore::open(&path).await {
                Err(LogError::StoreConstruction(msg)) => assert!(
                    msg.contains("unrecognised"),
                    "[{case}] refusal must name the cause, got: {msg}"
                ),
                Err(other) => panic!("[{case}] expected StoreConstruction, got {other:?}"),
                Ok(_) => panic!("[{case}] an unreadable layout marker was accepted"),
            }
        }
    }

    /// A directory that is already the per-shard layout but carries no
    /// marker — written between the per-shard change and the marker, or
    /// one whose marker was lost — must open and gain the marker, not
    /// be refused. The fjall-marker fallback correctly does not fire on
    /// it, and a false refusal here would be an outage rather than a
    /// safeguard.
    #[tokio::test(flavor = "multi_thread")]
    async fn unmarked_per_shard_layout_heals_instead_of_being_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unmarked");

        {
            let store = PersistentShardStore::open(&path).await.unwrap();
            store.create_shard(
                test_shard(),
                test_tenant(),
                NodeId(1),
                ShardConfig::default(),
            );
        }
        // Lose the marker, keeping the shard database.
        std::fs::remove_file(path.join(LAYOUT_MARKER_FILE)).unwrap();
        assert!(
            path.join(format!("{SHARD_DIR_PREFIX}{}", test_shard().0))
                .is_dir(),
            "precondition: the per-shard database must still be there"
        );

        let store = PersistentShardStore::open(&path)
            .await
            .expect("an unmarked per-shard layout must open, not be refused");
        store
            .shard_health(test_shard())
            .await
            .expect("the shard must still be restored");
        assert!(
            path.join(LAYOUT_MARKER_FILE).is_file(),
            "the marker must be rewritten so the directory is unambiguous next boot"
        );
    }

    /// The marker decides first; fjall's own database markers are only
    /// the fallback for a directory that has no marker of ours. This is
    /// the precedence rule the on-disk contract states, so it is pinned
    /// here rather than left implicit.
    #[tokio::test(flavor = "multi_thread")]
    async fn layout_marker_takes_precedence_over_fjall_database_markers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("both");

        // Leave fjall's root-level database markers in place...
        {
            let legacy = kiseki_raft::FjallLogStore::open(&path).unwrap();
            legacy.append(1u64, &b"old-delta".to_vec()).unwrap();
        }
        assert!(
            path.join("version").is_file() || path.join("keyspaces").is_dir(),
            "precondition: fjall's own markers must be present"
        );
        // ...but add ours, naming a layout this binary understands.
        std::fs::write(
            path.join(LAYOUT_MARKER_FILE),
            format!("{LAYOUT_MARKER_MAGIC} {LOG_LAYOUT_VERSION}\n"),
        )
        .unwrap();

        PersistentShardStore::open(&path)
            .await
            .expect("our marker must decide, not fjall's file names");
    }

    /// Step 3 — the opt-in sequence precheck. After step 1 a collision
    /// is structurally impossible, so this guard exists to catch a
    /// regression in the per-shard keying. The regression is simulated
    /// by planting a record at the sequence the next append will use.
    /// When it fires the write is REFUSED: silently continuing past a
    /// detected collision is the behaviour being removed.
    #[tokio::test(flavor = "multi_thread")]
    async fn sequence_precheck_refuses_an_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("precheck");
        let store = PersistentShardStore::open(&path)
            .await
            .unwrap()
            .with_sequence_precheck(true);
        store.create_shard(
            test_shard(),
            test_tenant(),
            NodeId(1),
            ShardConfig::default(),
        );

        // Plant a decodable record at sequence 1 — what a regressed
        // shared-keyspace layout would leave behind from another shard.
        let squatter = PersistedDelta {
            shard_id_bytes: *uuid::Uuid::from_u128(0xDEAD).as_bytes(),
            tenant_id_bytes: *test_tenant().0.as_bytes(),
            operation: 0,
            hashed_key: [0xEE; 32],
            payload: b"other-shard".to_vec(),
            has_inline_data: false,
            hlc_physical_ms: 1,
            hlc_logical: 0,
            hlc_node_id: 1,
            wall_millis: 1,
            wall_timezone: "UTC".into(),
            clock_quality: 0,
            chunk_refs: vec![],
        };
        store
            .shard_log(test_shard())
            .expect("create_shard opens the shard database")
            .append(1u64, &squatter)
            .unwrap();

        let err = store
            .append_delta(AppendDeltaRequest {
                shard_id: test_shard(),
                tenant_id: test_tenant(),
                operation: OperationType::Create,
                timestamp: test_timestamp(),
                hashed_key: [0x33; 32],
                chunk_refs: vec![],
                payload: b"would-overwrite".to_vec(),
                has_inline_data: false,
            })
            .await
            .expect_err("precheck must refuse a write onto an occupied sequence");
        match err {
            LogError::Io(e) => {
                assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists, "{e}");
                assert!(
                    e.to_string().contains(SEQUENCE_PRECHECK_ENV),
                    "error must name the knob, got: {e}"
                );
            }
            other => panic!("expected Io(AlreadyExists), got {other:?}"),
        }

        // The planted record is intact — refuse, do not overwrite.
        let kept: Option<PersistedDelta> =
            store.shard_log(test_shard()).unwrap().get(1u64).unwrap();
        assert_eq!(kept.expect("record must survive").payload, b"other-shard");
    }

    /// The knob is off unless explicitly enabled, and only by the
    /// documented values — paying a read-before-write on every append
    /// of the hot metadata path is not the right default for a case
    /// step 1 made structurally impossible.
    #[test]
    fn sequence_precheck_parses_only_explicit_opt_in() {
        if std::env::var(SEQUENCE_PRECHECK_ENV).is_ok() {
            eprintln!("{SEQUENCE_PRECHECK_ENV} set in this environment — skipping");
            return;
        }
        assert!(
            !sequence_precheck_from_env(),
            "{SEQUENCE_PRECHECK_ENV} must default to off"
        );
    }

    /// Step 1 — per-shard database. `MemShardStore` numbers sequences
    /// per shard from 1, so two shards each produce `SequenceNumber(1)`.
    /// With one shared `FjallLogStore` keyed on `index.to_be_bytes()`
    /// the second shard's delta 1 overwrites the first's, and `reload()`
    /// then reconstructs only the surviving shard — so the clobbered
    /// shard does not merely lose a delta, it ceases to exist.
    #[tokio::test(flavor = "multi_thread")]
    async fn two_shards_colliding_on_sequence_one_both_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("collide");

        let shard_a = ShardId(uuid::Uuid::from_u128(0xAA));
        let shard_b = ShardId(uuid::Uuid::from_u128(0xBB));

        {
            let store = PersistentShardStore::open(&path).await.unwrap();
            for s in [shard_a, shard_b] {
                store.create_shard(s, test_tenant(), NodeId(1), ShardConfig::default());
            }
            for (s, payload) in [
                (shard_a, b"shard-a-delta".to_vec()),
                (shard_b, b"shard-b-delta".to_vec()),
            ] {
                let seq = store
                    .append_delta(AppendDeltaRequest {
                        shard_id: s,
                        tenant_id: test_tenant(),
                        operation: OperationType::Create,
                        timestamp: test_timestamp(),
                        hashed_key: [0x11; 32],
                        chunk_refs: vec![],
                        payload,
                        has_inline_data: false,
                    })
                    .await
                    .unwrap();
                // Both shards really do hand back sequence 1 — this is
                // the collision's precondition, not an assumption.
                assert_eq!(seq, SequenceNumber(1), "shard {s:?} seq");
            }
        }

        {
            let store = PersistentShardStore::open(&path).await.unwrap();
            for (s, expected) in [
                (shard_a, b"shard-a-delta".as_slice()),
                (shard_b, b"shard-b-delta".as_slice()),
            ] {
                store
                    .shard_health(s)
                    .await
                    .unwrap_or_else(|e| panic!("shard {s:?} must survive reopen: {e:?}"));
                let deltas = store
                    .read_deltas(ReadDeltasRequest {
                        shard_id: s,
                        from: SequenceNumber(1),
                        to: SequenceNumber(1),
                    })
                    .await
                    .unwrap_or_else(|e| panic!("shard {s:?} read: {e:?}"));
                assert_eq!(deltas.len(), 1, "shard {s:?} must keep its delta");
                assert_eq!(
                    deltas[0].payload.ciphertext, expected,
                    "shard {s:?} delta clobbered by the other shard's sequence 1"
                );
            }
        }
    }

    /// Step 0 premise probe: shard existence must not depend on delta
    /// survival. `create_shard` already writes a `shard:<uuid>` record
    /// via `set_meta` (`persistent_store.rs:83`), but `reload()` never
    /// reads it — it reconstructs shards only from the deltas it finds.
    /// A shard with zero deltas therefore vanishes across a restart.
    #[tokio::test(flavor = "multi_thread")]
    async fn shard_with_no_deltas_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty-shard");

        {
            let store = PersistentShardStore::open(&path).await.unwrap();
            store.create_shard(
                test_shard(),
                test_tenant(),
                NodeId(1),
                ShardConfig::default(),
            );
            store
                .shard_health(test_shard())
                .await
                .expect("shard must exist before restart");
        }

        {
            let store = PersistentShardStore::open(&path).await.unwrap();
            let info = store.shard_health(test_shard()).await.expect(
                "a shard with zero deltas must survive a restart — shard \
                 existence must not depend on delta survival",
            );
            assert_eq!(info.shard_id, test_shard());
            assert_eq!(info.tenant_id, test_tenant());
        }
    }

    /// Drive the backing fjall store into its terminal failure state
    /// (`Error::Poisoned`) by clobbering its directory and then writing
    /// until the flush worker trips. Returns the error text of the first
    /// failed backing-store append, or `None` if the store never failed
    /// within the bound (in which case the caller skips the assertion
    /// rather than asserting on a store that is still healthy).
    fn poison_backing_store(store: &PersistentShardStore, dir: &std::path::Path) -> Option<String> {
        let shard_log = store.shard_log(test_shard())?;
        std::fs::remove_dir_all(dir).ok()?;
        std::fs::write(dir, b"not a directory").ok()?;

        let filler: Vec<u8> = vec![0x5A; 64 * 1024];
        for i in 1_000_000u64..1_040_000 {
            if let Err(e) = shard_log.append(i, &filler) {
                return Some(format!("{e}"));
            }
        }
        None
    }

    /// I-L2 (durable before ack): `append_delta` wrote the delta to the
    /// backing fjall store with `let _ = self.store.append(...)` and then
    /// returned `Ok(seq)` regardless. A backing-store write that was
    /// discarded was therefore acked as a durable success, and nothing
    /// downstream re-checks it — `flush`/`fsync_pending` only persist what
    /// already reached the store, and `read_deltas` is served from the
    /// in-memory mirror, so a dropped durable write is invisible until a
    /// restart silently loses it.
    ///
    /// The failure is injected through the real backing store: once its
    /// directory is gone, fjall's flush worker poisons the database and
    /// every subsequent `append` returns `Error::Poisoned`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "slow: writes ~1 GiB through fjall to trip its poison flag"]
    async fn append_delta_surfaces_a_failed_durable_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ack");
        let store = PersistentShardStore::open(&path).await.unwrap();
        store.create_shard(
            test_shard(),
            test_tenant(),
            NodeId(1),
            ShardConfig::default(),
        );

        let req = |key: [u8; 32]| AppendDeltaRequest {
            shard_id: test_shard(),
            tenant_id: test_tenant(),
            operation: OperationType::Create,
            timestamp: test_timestamp(),
            hashed_key: key,
            chunk_refs: vec![],
            payload: b"payload".to_vec(),
            has_inline_data: false,
        };

        // Baseline: a healthy store acks.
        store
            .append_delta(req([0x01; 32]))
            .await
            .expect("healthy append must succeed");

        let Some(backing_err) = poison_backing_store(&store, &path) else {
            // The backing store refused to fail within the bound. Assert
            // nothing rather than assert against a healthy store.
            eprintln!("backing store never failed — nothing to assert, skipping");
            return;
        };
        eprintln!("backing store now failing with: {backing_err}");

        // Confirm the injection really is live for the next write.
        store
            .shard_log(test_shard())
            .expect("shard log database must exist")
            .append(2_000_000u64, &b"probe".to_vec())
            .expect_err("backing store must still be failing");

        let result = store.append_delta(req([0x02; 32])).await;
        assert!(
            result.is_err(),
            "I-L2: append_delta acked {result:?} while the durable write \
             failed with: {backing_err}",
        );
    }
}
