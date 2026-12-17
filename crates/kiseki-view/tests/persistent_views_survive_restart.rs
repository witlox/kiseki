#![allow(clippy::unwrap_used, clippy::expect_used)]
//! ADR-040: persistent `ViewStore` must survive process restart.
//!
//! Pins the contract that the symmetric ADR-040 §D11 line ("`ViewStore`:
//! all of it persists") imposes: a view created + advanced + reopened
//! must come back with the same descriptor, state, and watermark.
//!
//! Without `kiseki-view::persistent::PersistentFjallStorage` this test
//! fails to compile (the module doesn't exist) — that's the red
//! signal driving the implementation.
//!
//! The second test pins the ADR-004 refusal: a view store left behind
//! by the redb backend (ADR-022 rev-2 … rev-6) must make the open
//! fail loudly rather than boot onto an empty view set.

use kiseki_common::ids::{OrgId, SequenceNumber, ShardId, ViewId};
use kiseki_view::persistent::{PersistentFjallStorage, PersistentStoreError};
use kiseki_view::view::{ViewOps, ViewStore};
use kiseki_view::{ConsistencyModel, ProtocolSemantics, ViewDescriptor, ViewState};

fn descriptor_for(view_id: ViewId) -> ViewDescriptor {
    ViewDescriptor {
        view_id,
        tenant_id: OrgId(uuid::Uuid::from_u128(1)),
        source_shards: vec![ShardId(uuid::Uuid::from_u128(2))],
        protocol: ProtocolSemantics::Posix,
        consistency: ConsistencyModel::ReadYourWrites,
        discardable: true,
        version: 1,
    }
}

#[test]
fn views_and_watermarks_survive_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    // fjall's unit of storage is a directory, not a file.
    let path = dir.path().join("views");

    let view_id = ViewId(uuid::Uuid::from_u128(0xC0DE));
    let descriptor = descriptor_for(view_id);

    // Open the persistent store, create a view, advance its watermark
    // to a non-trivial value, then drop everything (= simulate process
    // exit).
    {
        let storage = PersistentFjallStorage::open(&path).expect("open persistent view storage");
        let mut store = ViewStore::with_storage(Box::new(storage));
        store.create_view(descriptor.clone()).expect("create_view");
        store
            .advance_watermark(view_id, SequenceNumber(42), Some(1_700_000_000_000))
            .expect("advance_watermark");
        // Confirm in-process state is what we expect before the drop.
        let view = store.get_view(view_id).expect("get_view pre-drop");
        assert_eq!(view.watermark, SequenceNumber(42));
        assert_eq!(view.state, ViewState::Active);
    }

    // Re-open from the same path. The view + state + watermark must
    // be present without any replay.
    let storage = PersistentFjallStorage::open(&path).expect("re-open persistent view storage");
    let store = ViewStore::with_storage(Box::new(storage));

    let view = store
        .get_view(view_id)
        .expect("view should exist after reopen");
    assert_eq!(
        view.descriptor.view_id, view_id,
        "descriptor.view_id must round-trip across restart",
    );
    assert_eq!(
        view.descriptor.tenant_id, descriptor.tenant_id,
        "descriptor.tenant_id must round-trip",
    );
    assert_eq!(
        view.descriptor.source_shards, descriptor.source_shards,
        "descriptor.source_shards must round-trip",
    );
    assert_eq!(
        view.state,
        ViewState::Active,
        "state must round-trip — Active became Active after watermark > 0",
    );
    assert_eq!(
        view.watermark,
        SequenceNumber(42),
        "watermark must be exactly what we last persisted, not 0",
    );
    assert!(
        view.pins.is_empty(),
        "pins are session-scoped (TTL'd in ms); reopening drops them \
         and clients re-acquire — see ADR-040 §D11",
    );
}

/// ADR-004 / ADR-022 rev-7: a `views.redb` file left by the previous
/// backend must stop the open, not be stepped over. Booting onto an
/// empty view set while the operator's descriptors sit unread on disk
/// is the data-loss shape the refusal exists to prevent.
#[test]
fn legacy_redb_view_store_is_refused_not_ignored() {
    let dir = tempfile::tempdir().expect("tempdir");
    let legacy = dir.path().join("views.redb");
    std::fs::write(
        &legacy,
        b"not really a redb file, but it is at the redb path",
    )
    .expect("write legacy file");

    // The new path is the sibling directory `views/`. A bare
    // `create_dir_all` + open would ignore `views.redb` entirely.
    let path = dir.path().join("views");
    let Err(err) = PersistentFjallStorage::open(&path) else {
        panic!("open must refuse while views.redb is present");
    };
    assert!(
        matches!(err, PersistentStoreError::LegacyRedbLayout(_)),
        "expected LegacyRedbLayout, got {err:?}",
    );
    let msg = err.to_string();
    assert!(
        msg.contains("views.redb"),
        "the refusal must name the file the operator has to deal with: {msg}",
    );
    assert!(
        msg.contains("ADR-004"),
        "the refusal must cite the pre-1.0 no-migration stance: {msg}",
    );

    // And it must clear once the operator has dealt with the file.
    std::fs::remove_file(&legacy).expect("remove legacy file");
    PersistentFjallStorage::open(&path).expect("open after the legacy file is gone");
}

/// The legacy path handed in directly (a caller that still passes
/// `.../views.redb`) is refused by the same check rather than by an
/// opaque fjall "not a directory" I/O error.
#[test]
fn legacy_redb_path_passed_directly_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let legacy = dir.path().join("views.redb");
    std::fs::write(&legacy, b"redb header would be here").expect("write legacy file");

    let Err(err) = PersistentFjallStorage::open(&legacy) else {
        panic!("open on the legacy file itself must refuse");
    };
    assert!(
        matches!(err, PersistentStoreError::LegacyRedbLayout(_)),
        "expected LegacyRedbLayout, got {err:?}",
    );
}
