//! Fjall-backed `ViewStorage` impl (ADR-040; ADR-022 rev-7).
//!
//! Replaces `PersistentRedbStorage`. The swap is **not** a
//! performance change — ADR-022 rev-2/3/4 kept this store on redb
//! precisely because watermark checkpoints are low-frequency. It is a
//! dependency change: redb was the last backend with exactly two
//! call sites left in the workspace, and carrying a second embedded
//! storage engine (plus its `thiserror@1` duplicate) for them costs
//! more than the two ports do.
//!
//! Storage layout (one fjall database, two keyspaces):
//!
//!   VIEWS: `view_id.0.as_bytes()` → `[1 byte schema_version][postcard(PersistedView)]`
//!   META:  fixed byte keys → variable bytes (`last_applied_seq`,
//!          `schema_version`)
//!
//! The record encoding is byte-identical to the redb impl's; only
//! the container changed. There is still no LRU cache: the working
//! set of views is tiny (typically 1 per-tenant + a few service
//! views), so a point read per lookup is cheap. The composition
//! equivalent caches because it can hold millions of entries.
//!
//! ## Locking
//!
//! None. fjall's `Database` and `Keyspace` are `Clone + Send + Sync`
//! and serialize writers on the journal mutex internally, so the
//! `Mutex<Database>` the redb impl needed is gone.
//!
//! ## Durability
//!
//! Every write commits with `PersistMode::SyncAll` — one fsync per
//! mutation, the same contract redb's `txn.commit()` gave. This
//! store deliberately has **no** eventual-durability knob and no
//! flusher handle: the write rate is a view create/discard or a
//! watermark advance, and the composition store's group-commit
//! machinery exists for rates this path does not reach. The loss
//! window is therefore unchanged by the migration (zero).
//!
//! ## Path shape — and the ADR-004 refusal
//!
//! redb: `<data_dir>/metadata/views.redb` (a file).
//! fjall: `<data_dir>/metadata/views/` (a directory).
//!
//! A data directory written by the redb build therefore still holds
//! `views.redb`, which this backend cannot read. Opening the sibling
//! directory and ignoring it would boot the node with an empty view
//! set while the operator's descriptors sit unread on disk — a
//! data-loss shape, not a migration. [`PersistentFjallStorage::open`]
//! refuses instead; see
//! [`PersistentFjallStorage::reject_legacy_redb_store`].
//!
//! No layout marker of our own is needed here (unlike
//! `kiseki_log::PersistentShardStore`, where both the old and the new
//! layout were fjall directories and only a marker could tell them
//! apart): `views.redb` is a path **this project chose**, not a redb
//! implementation detail, and a file is distinguishable from a
//! directory. The check keys on something we own either way.

use std::path::Path;

use ::fjall::{Database, Keyspace, KeyspaceCreateOptions, PersistMode};
use kiseki_common::ids::{SequenceNumber, ViewId};

use super::storage::{PersistedView, PersistentStoreError, ViewStorage};

// -- Schema -----------------------------------------------------------------

/// Current on-disk schema version for stored `PersistedView`
/// records. Bumped on incompatible changes per ADR-040 §D8.
///
/// Deliberately this store's own constant, not the workspace-wide
/// `kiseki_raft::fjall_log_store::RECORD_SCHEMA_VERSION`: that one is
/// shared by every store built on the Raft log, so bumping it for a
/// `PersistedView` change would invalidate unrelated records.
pub const VIEW_RECORD_SCHEMA_VERSION: u8 = 1;

const KS_VIEWS: &str = "views";
const KS_META: &str = "meta";

/// File name the redb backend used for this store, relative to the
/// metadata directory. Load-bearing for the legacy refusal — see the
/// module docs.
const LEGACY_REDB_FILE_NAME: &str = "views.redb";

mod meta_keys {
    pub const SCHEMA_VERSION: &[u8] = b"schema_version";
    pub const LAST_APPLIED_SEQ: &[u8] = b"last_applied_seq";
}

// -- Encoding helpers -------------------------------------------------------

fn encode_view(view: &PersistedView) -> Result<Vec<u8>, PersistentStoreError> {
    let mut out = Vec::with_capacity(128);
    out.push(VIEW_RECORD_SCHEMA_VERSION);
    out.extend_from_slice(&postcard::to_stdvec(view)?);
    Ok(out)
}

fn decode_view(bytes: &[u8]) -> Result<PersistedView, PersistentStoreError> {
    let Some((&version, payload)) = bytes.split_first() else {
        return Err(PersistentStoreError::Decode("empty record".to_owned()));
    };
    if version > VIEW_RECORD_SCHEMA_VERSION {
        return Err(PersistentStoreError::SchemaTooNew {
            found: version,
            supported: VIEW_RECORD_SCHEMA_VERSION,
        });
    }
    Ok(postcard::from_bytes(payload)?)
}

// -- Backend -----------------------------------------------------------------

/// Fjall-backed `ViewStorage`.
pub struct PersistentFjallStorage {
    db: Database,
    views: Keyspace,
    meta: Keyspace,
}

impl PersistentFjallStorage {
    /// Open or create the views database at `path` (a **directory**).
    /// On first open the schema-version meta key is written; on
    /// subsequent opens it is validated and a version higher than
    /// [`VIEW_RECORD_SCHEMA_VERSION`] fails closed with
    /// [`PersistentStoreError::SchemaTooNew`] — an older binary
    /// against a newer data dir gets a clear surface instead of a
    /// partial read.
    ///
    /// # Errors
    /// - [`PersistentStoreError::LegacyRedbLayout`] if a redb view
    ///   store from ADR-022 rev-2 … rev-6 is present.
    /// - [`PersistentStoreError::SchemaTooNew`] as above.
    /// - [`PersistentStoreError::Fjall`] on any backend failure.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, PersistentStoreError> {
        let path = path.as_ref();
        Self::reject_legacy_redb_store(path)?;

        let db = Database::builder(path).open()?;
        let views = db.keyspace(KS_VIEWS, KeyspaceCreateOptions::default)?;
        let meta = db.keyspace(KS_META, KeyspaceCreateOptions::default)?;

        // Schema-version check-or-insert.
        //
        // The redb impl did this inside the one write transaction
        // that also created both tables, so a crash mid-open left
        // neither. The fjall equivalent splits into a DDL step
        // (`db.keyspace`, idempotent — it re-creates on the next
        // open) and one data write, which rides a `WriteBatch` so it
        // is a single atomic journal commit across the database. A
        // crash between the two heals exactly as redb's aborted
        // transaction did: keyspaces present, no stamp, stamp
        // written on the next open.
        //
        // Note what this is *not*: the batch carries one entry
        // against one keyspace, because there is no second row to
        // write at open time. Every other operation on this store
        // touches a single keyspace too, so a cross-keyspace batch
        // has no load-bearing use here yet. It is written as a batch
        // so a future second meta row joins it atomically rather
        // than being appended as a second commit.
        if let Some(slice) = meta.get(meta_keys::SCHEMA_VERSION)? {
            let &found = slice.first().ok_or_else(|| {
                PersistentStoreError::Decode("schema_version row is empty".to_owned())
            })?;
            if found > VIEW_RECORD_SCHEMA_VERSION {
                return Err(PersistentStoreError::SchemaTooNew {
                    found,
                    supported: VIEW_RECORD_SCHEMA_VERSION,
                });
            }
        } else {
            let mut batch = db.batch().durability(Some(PersistMode::SyncAll));
            batch.insert(
                &meta,
                meta_keys::SCHEMA_VERSION,
                [VIEW_RECORD_SCHEMA_VERSION].as_slice(),
            );
            batch.commit()?;
        }

        Ok(Self { db, views, meta })
    }

    /// Refuse to open next to — or on top of — a view store written
    /// by the redb backend.
    ///
    /// Two shapes, one verdict:
    /// - `path` is itself a file: a caller still passing the old
    ///   `views.redb` path. Without this check fjall would fail with
    ///   an opaque "not a directory" I/O error.
    /// - [`LEGACY_REDB_FILE_NAME`] sits beside `path`: the data
    ///   directory was written by the redb build and we are about to
    ///   create an empty `views/` beside it.
    ///
    /// Pre-1.0 (ADR-004) no migration tool ships, so the resolution
    /// is the operator's: delete the file. Views are not lost in the
    /// sense that matters operationally — the bootstrap protocol view
    /// is re-installed at boot from deterministic ids, and
    /// client-created views are re-created by `create_view` with
    /// watermarks re-advanced by the stream processor from the log.
    /// What must not happen is that choice being made silently.
    fn reject_legacy_redb_store(path: &Path) -> Result<(), PersistentStoreError> {
        let legacy = if path.is_file() {
            // A caller still passing the old file path.
            Some(path.to_path_buf())
        } else {
            // The old file sitting beside the new directory. Named
            // explicitly rather than derived from `path`'s stem: the
            // redb store was always `views.redb` in the metadata
            // directory, whatever the new directory ends up called.
            let sibling = path.with_file_name(LEGACY_REDB_FILE_NAME);
            sibling.is_file().then_some(sibling)
        };
        let Some(legacy) = legacy else {
            return Ok(());
        };
        Err(PersistentStoreError::LegacyRedbLayout(format!(
            "{legacy} is a redb view store from ADR-022 rev-2 … rev-6; the \
             fjall view store (rev-7) cannot read it, and opening {path} \
             beside it would start this node from an empty view set while \
             those descriptors sit unread on disk. Pre-1.0: no migration \
             tool ships (ADR-004) — delete {legacy} once you accept that \
             client-created views must be re-created (the bootstrap \
             protocol view is re-installed automatically and watermarks \
             re-advance from the log).",
            legacy = legacy.display(),
            path = path.display(),
        )))
    }

    /// Commit barrier shared by every mutation: one fsync, matching
    /// redb's per-transaction commit. See the module docs for why
    /// there is no buffered mode.
    fn persist(&self) -> Result<(), PersistentStoreError> {
        self.db.persist(PersistMode::SyncAll)?;
        Ok(())
    }
}

impl ViewStorage for PersistentFjallStorage {
    fn get(&self, id: ViewId) -> Result<Option<PersistedView>, PersistentStoreError> {
        match self.views.get(id.0.as_bytes())? {
            None => Ok(None),
            Some(slice) => Ok(Some(decode_view(slice.as_ref())?)),
        }
    }

    fn count(&self) -> Result<u64, PersistentStoreError> {
        Ok(self.views.len()? as u64)
    }

    fn list_all(&self) -> Result<Vec<PersistedView>, PersistentStoreError> {
        let mut out = Vec::new();
        for entry in self.views.iter() {
            let (_k, v) = entry.into_inner()?;
            out.push(decode_view(v.as_ref())?);
        }
        Ok(out)
    }

    fn put(&mut self, view: PersistedView) -> Result<(), PersistentStoreError> {
        let bytes = encode_view(&view)?;
        self.views
            .insert(view.descriptor.view_id.0.as_bytes(), bytes.as_slice())?;
        self.persist()
    }

    fn remove(&mut self, id: ViewId) -> Result<bool, PersistentStoreError> {
        // fjall's `remove` is a tombstone write and reports nothing
        // about the prior state, so the `bool` the trait promises
        // needs a pre-read. Same shape as the composition store's
        // `remove`.
        let existed = self.views.get(id.0.as_bytes())?.is_some();
        self.views.remove(id.0.as_bytes())?;
        self.persist()?;
        Ok(existed)
    }

    fn last_applied_seq(&self) -> Result<SequenceNumber, PersistentStoreError> {
        let Some(slice) = self.meta.get(meta_keys::LAST_APPLIED_SEQ)? else {
            return Ok(SequenceNumber(0));
        };
        let bytes = slice.as_ref();
        let arr: [u8; 8] = bytes.try_into().map_err(|_| {
            PersistentStoreError::Decode(format!(
                "last_applied_seq has {} bytes; expected 8",
                bytes.len()
            ))
        })?;
        Ok(SequenceNumber(u64::from_le_bytes(arr)))
    }

    fn set_last_applied_seq(&mut self, seq: SequenceNumber) -> Result<(), PersistentStoreError> {
        self.meta
            .insert(meta_keys::LAST_APPLIED_SEQ, seq.0.to_le_bytes().as_slice())?;
        self.persist()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use kiseki_common::ids::{OrgId, ShardId};

    use crate::descriptor::ViewDescriptor;
    use crate::view::ViewState;
    use crate::{ConsistencyModel, ProtocolSemantics};

    fn sample_view(n: u128) -> PersistedView {
        PersistedView {
            descriptor: ViewDescriptor {
                view_id: ViewId(uuid::Uuid::from_u128(n)),
                tenant_id: OrgId(uuid::Uuid::from_u128(1)),
                source_shards: vec![ShardId(uuid::Uuid::from_u128(2))],
                protocol: ProtocolSemantics::Posix,
                consistency: ConsistencyModel::ReadYourWrites,
                discardable: true,
                version: 1,
            },
            state: ViewState::Active,
            watermark: SequenceNumber(7),
            last_advanced_ms: 1_700_000_000_000,
            next_pin_id: 3,
        }
    }

    /// The ADR-040 §D8 fail-closed rule: a data directory stamped by
    /// a newer binary must refuse to open, not be read partially.
    /// The redb impl had this branch and no test for it.
    #[test]
    fn open_refuses_a_schema_version_newer_than_this_binary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("views");

        // First open stamps the current version and succeeds.
        drop(PersistentFjallStorage::open(&path).expect("first open"));

        // Forge a future stamp the way a newer binary would have
        // written it, through the same keyspace.
        {
            let db = Database::builder(&path).open().unwrap();
            let meta = db
                .keyspace(KS_META, KeyspaceCreateOptions::default)
                .unwrap();
            meta.insert(
                meta_keys::SCHEMA_VERSION,
                [VIEW_RECORD_SCHEMA_VERSION + 1].as_slice(),
            )
            .unwrap();
            db.persist(PersistMode::SyncAll).unwrap();
        }

        let Err(err) = PersistentFjallStorage::open(&path) else {
            panic!("open must refuse a too-new schema stamp");
        };
        match err {
            PersistentStoreError::SchemaTooNew { found, supported } => {
                assert_eq!(found, VIEW_RECORD_SCHEMA_VERSION + 1);
                assert_eq!(supported, VIEW_RECORD_SCHEMA_VERSION);
            }
            other => panic!("expected SchemaTooNew, got {other:?}"),
        }
    }

    /// An equal-or-older stamp is accepted — the fail-closed rule is
    /// strictly "newer", so this pins that `open` did not become
    /// fail-closed on its own stamp.
    #[test]
    fn open_accepts_its_own_stamp_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("views");
        drop(PersistentFjallStorage::open(&path).expect("first open"));
        drop(PersistentFjallStorage::open(&path).expect("second open"));
    }

    /// A record whose per-row version byte is too new is refused on
    /// read, independent of the meta stamp (the two checks are
    /// separate in ADR-040 §D8 and both existed in the redb impl).
    #[test]
    fn decode_refuses_a_record_version_newer_than_this_binary() {
        let mut bytes = encode_view(&sample_view(0xBEEF)).unwrap();
        bytes[0] = VIEW_RECORD_SCHEMA_VERSION + 1;
        match decode_view(&bytes) {
            Err(PersistentStoreError::SchemaTooNew { found, supported }) => {
                assert_eq!(found, VIEW_RECORD_SCHEMA_VERSION + 1);
                assert_eq!(supported, VIEW_RECORD_SCHEMA_VERSION);
            }
            other => panic!("expected SchemaTooNew, got {other:?}"),
        }
    }

    /// `remove` must report whether the row existed — fjall's own
    /// `remove` does not, so this is the pre-read's contract.
    #[test]
    fn remove_reports_prior_existence() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = PersistentFjallStorage::open(dir.path().join("views")).unwrap();
        let v = sample_view(0x11);
        let id = v.descriptor.view_id;
        s.put(v).unwrap();
        assert_eq!(s.count().unwrap(), 1);
        assert!(s.remove(id).unwrap(), "first remove sees the row");
        assert!(!s.remove(id).unwrap(), "second remove sees nothing");
        assert_eq!(s.count().unwrap(), 0);
    }

    /// `last_applied_seq` round-trips and defaults to 0. No caller
    /// drives these two methods today (`ViewStore` uses only
    /// `list_all` + `put`), so the test is the only thing holding the
    /// encoding to its 8-byte LE contract.
    #[test]
    fn last_applied_seq_defaults_to_zero_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = PersistentFjallStorage::open(dir.path().join("views")).unwrap();
        assert_eq!(s.last_applied_seq().unwrap(), SequenceNumber(0));
        s.set_last_applied_seq(SequenceNumber(9_001)).unwrap();
        assert_eq!(s.last_applied_seq().unwrap(), SequenceNumber(9_001));
    }

    #[test]
    fn list_all_returns_every_stored_view() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = PersistentFjallStorage::open(dir.path().join("views")).unwrap();
        for n in 1..=3u128 {
            s.put(sample_view(n)).unwrap();
        }
        let mut ids: Vec<u128> = s
            .list_all()
            .unwrap()
            .into_iter()
            .map(|v| v.descriptor.view_id.0.as_u128())
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2, 3]);
    }
}
