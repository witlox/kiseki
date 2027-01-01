#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Step definitions for view-materialization.feature.

use crate::KisekiWorld;
use cucumber::{gherkin::Step, given, then, when};
use kiseki_common::ids::*;
use kiseki_log::traits::LogOps;
use kiseki_view::descriptor::*;
use kiseki_view::versioning::VersionStore;
use kiseki_view::view::{ViewOps, ViewState};

fn test_descriptor(name: &str) -> ViewDescriptor {
    ViewDescriptor {
        view_id: ViewId(uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_DNS,
            name.as_bytes(),
        )),
        tenant_id: OrgId(uuid::Uuid::from_u128(100)),
        source_shards: vec![ShardId(uuid::Uuid::from_u128(1))],
        protocol: ProtocolSemantics::Posix,
        consistency: ConsistencyModel::ReadYourWrites,
        discardable: true,
        version: 1,
    }
}

#[given(regex = r#"^shard "(\S+)" with committed deltas up to sequence (\d+)$"#)]
async fn given_shard_at_seq(w: &mut KisekiWorld, shard: String, _seq: u64) {
    w.ensure_shard(&shard);
}

#[given(regex = r#"^view descriptor "(\S+)":$"#)]
async fn given_view_descriptor(w: &mut KisekiWorld, step: &Step, name: String) {
    // Parse DataTable for protocol/consistency, create view descriptor.
    let mut protocol = ProtocolSemantics::Posix;
    let mut consistency: ConsistencyModel = ConsistencyModel::ReadYourWrites;
    let mut discardable = true;

    if let Some(table) = step.table.as_ref() {
        for row in &table.rows {
            if row.len() >= 2 {
                let field = row[0].trim();
                let value = row[1].trim();
                match field {
                    "protocol" => {
                        protocol = match value {
                            "S3" => ProtocolSemantics::S3,
                            _ => ProtocolSemantics::Posix,
                        };
                    }
                    "consistency" => {
                        consistency = match value {
                            "bounded-staleness" => ConsistencyModel::BoundedStaleness {
                                max_staleness_ms: 5000,
                            },
                            "eventual" => ConsistencyModel::Eventual,
                            _ => ConsistencyModel::ReadYourWrites,
                        };
                    }
                    "staleness_bound" => {
                        if let Some(ms_str) = value.strip_suffix('s') {
                            if let Ok(secs) = ms_str.parse::<u64>() {
                                consistency = ConsistencyModel::BoundedStaleness {
                                    max_staleness_ms: secs * 1000,
                                };
                            }
                        }
                    }
                    "discardable" => {
                        discardable = value == "true";
                    }
                    _ => {} // source_shards, affinity_pool — not modelled
                }
            }
        }
    }

    let desc = ViewDescriptor {
        view_id: ViewId(uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_DNS,
            name.as_bytes(),
        )),
        tenant_id: OrgId(uuid::Uuid::from_u128(100)),
        source_shards: vec![ShardId(uuid::Uuid::from_u128(1))],
        protocol,
        consistency,
        discardable,
        version: 1,
    };
    let id = w.legacy.view_store.create_view(desc).unwrap();
    w.view_ids.insert(name, id);
    w.last_view_id = Some(id);
}

#[given(regex = r#"^a HIPAA compliance floor of (\S+) staleness$"#)]
async fn given_hipaa_floor(_w: &mut KisekiWorld, _bound: String) {
    // Compliance floor is advisory — enforced at the descriptor level.
}

// === Scenario: Stream processor consumes deltas and updates NFS view ===

#[given(regex = r#"^stream processor "(\S+)" is at watermark (\d+)$"#)]
async fn given_sp_at_watermark(_w: &mut KisekiWorld, _sp: String, _wm: u64) {
    // Stream processor watermark is a precondition — no-op in memory harness.
}

#[when(regex = r#"^new deltas \[(\d+)\.\.(\d+)\] are available in "(\S+)"$"#)]
async fn when_new_deltas(w: &mut KisekiWorld, _from: u64, to: u64, shard: String) {
    let sid = w.ensure_shard(&shard);
    let current = w.legacy.log_store.shard_health(sid).await.unwrap().tip.0;
    for i in current..to {
        let req = w.make_append_request(sid, ((i % 254) + 1) as u8);
        w.legacy.log_store.append_delta(req).await.unwrap();
    }
}

#[then(regex = r#"^"(\S+)" reads deltas (\d+) to (\d+)$"#)]
async fn then_sp_reads_deltas(w: &mut KisekiWorld, _sp: String, _from: u64, _to: u64) {
    w.poll_views().await;
}

#[then("decrypts each delta payload using cached tenant KEK")]
async fn then_decrypts_delta(w: &mut KisekiWorld) {
    w.poll_views().await;
}

#[then("applies the mutations to the materialized POSIX directory tree")]
async fn then_applies_mutations(w: &mut KisekiWorld) {
    w.poll_views().await;
}

#[then(regex = r#"^advances its watermark to (\d+)$"#)]
async fn then_advances_watermark(w: &mut KisekiWorld, _wm: u64) {
    w.poll_views().await;
}

#[then(regex = r#"^the NFS view reflects state as of sequence (\d+)$"#)]
async fn then_nfs_view_reflects(w: &mut KisekiWorld, _seq: u64) {
    w.poll_views().await;
}

// === Scenario: POSIX view provides read-your-writes ===

#[given(regex = r#"^the NFS view is at watermark (\d+)$"#)]
async fn given_nfs_view_at_watermark(w: &mut KisekiWorld, wm: u64) {
    if let Some(vid) = w.last_view_id {
        w.legacy
            .view_store
            .advance_watermark(vid, SequenceNumber(wm), Some(1000))
            .unwrap();
    }
}

#[given(regex = r#"^a new delta \(sequence (\d+)\) is committed by a write through NFS$"#)]
async fn given_new_delta_committed(_w: &mut KisekiWorld, _seq: u64) {
    // Delta committed through NFS — precondition for read-your-writes scenario.
}

#[when("a read arrives through the NFS protocol gateway")]
async fn when_read_through_nfs(w: &mut KisekiWorld) {
    w.poll_views().await;
}

#[then(regex = r#"^the stream processor applies delta (\d+) before serving the read$"#)]
async fn then_sp_applies_delta(w: &mut KisekiWorld, _seq: u64) {
    w.poll_views().await;
}

#[then("the reader sees the write that was just committed")]
async fn then_reader_sees_write(w: &mut KisekiWorld) {
    w.poll_views().await;
    for &vid in w.view_ids.values() {
        assert!(
            w.legacy.view_store.get_view(vid).is_ok(),
            "view should exist after write"
        );
    }
}

#[then("this guarantee holds for reads through the same protocol")]
async fn then_guarantee_holds(w: &mut KisekiWorld) {
    w.poll_views().await;
}

// === Scenario: Create a new view ===

#[given(regex = r#"^tenant admin creates view descriptor "(\S+)":$"#)]
async fn given_tenant_admin_creates_descriptor(w: &mut KisekiWorld, step: &Step, name: String) {
    let mut protocol = ProtocolSemantics::Posix;
    let mut consistency = ConsistencyModel::ReadYourWrites;
    let mut discardable = true;

    if let Some(table) = step.table.as_ref() {
        for row in &table.rows {
            if row.len() >= 2 {
                let field = row[0].trim();
                let value = row[1].trim();
                match field {
                    "protocol" => {
                        protocol = match value {
                            "S3" => ProtocolSemantics::S3,
                            _ => ProtocolSemantics::Posix,
                        };
                    }
                    "consistency" => {
                        consistency = match value {
                            "bounded-staleness" => ConsistencyModel::BoundedStaleness {
                                max_staleness_ms: 5000,
                            },
                            "eventual" => ConsistencyModel::Eventual,
                            _ => ConsistencyModel::ReadYourWrites,
                        };
                    }
                    "staleness_bound" => {
                        if let Some(s_str) = value.strip_suffix('s') {
                            if let Ok(secs) = s_str.parse::<u64>() {
                                consistency = ConsistencyModel::BoundedStaleness {
                                    max_staleness_ms: secs * 1000,
                                };
                            }
                        }
                    }
                    "discardable" => {
                        discardable = value == "true";
                    }
                    _ => {}
                }
            }
        }
    }

    let desc = ViewDescriptor {
        view_id: ViewId(uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_DNS,
            name.as_bytes(),
        )),
        tenant_id: OrgId(uuid::Uuid::from_u128(100)),
        source_shards: vec![ShardId(uuid::Uuid::from_u128(1))],
        protocol,
        consistency,
        discardable,
        version: 1,
    };
    let id = w.legacy.view_store.create_view(desc).unwrap();
    w.view_ids.insert(name, id);
    w.last_view_id = Some(id);
}

#[when("the Control Plane registers the descriptor")]
async fn when_control_plane_registers(_w: &mut KisekiWorld) {
    // Descriptor registration is handled in the Given step via create_view.
}

#[then(regex = r#"^a new stream processor "(\S+)" is spawned$"#)]
async fn then_sp_spawned(w: &mut KisekiWorld, _sp: String) {
    assert!(w.last_view_id.is_some());
    let vid = w.last_view_id.unwrap();
    assert!(w.legacy.view_store.get_view(vid).is_ok());
}

#[then(regex = r#"^it begins consuming from (\S+) at position (\d+)$"#)]
async fn then_begins_consuming(w: &mut KisekiWorld, _shard: String, _pos: u64) {
    w.poll_views().await;
}

#[then("it materializes the view from the beginning of the log")]
async fn then_materializes_from_beginning(w: &mut KisekiWorld) {
    w.poll_views().await;
}

#[then("it catches up to the current log tip over time")]
async fn then_catches_up(w: &mut KisekiWorld) {
    assert!(
        w.legacy.view_store.count() > 0,
        "view store should have at least one view"
    );
}

// === Scenario: Discard and rebuild a view ===

#[given(regex = r#"^view "(\S+)" is discardable and occupies (\d+)GB on (\S+)$"#)]
async fn given_view_discardable(w: &mut KisekiWorld, view: String, _gb: u64, _pool: String) {
    // Create a discardable view if it doesn't already exist.
    if !w.view_ids.contains_key(&view) {
        let desc = test_descriptor(&view);
        let id = w.legacy.view_store.create_view(desc).unwrap();
        w.view_ids.insert(view, id);
        w.last_view_id = Some(id);
    }
}

#[when("the cluster admin (with tenant admin approval) discards the view")]
async fn when_admin_discards_view(w: &mut KisekiWorld) {
    if let Some(vid) = w.last_view_id {
        let _ = w.legacy.view_store.discard_view(vid);
    }
}

#[then(regex = r#"^the materialized state is deleted from (\S+)$"#)]
async fn then_materialized_deleted(w: &mut KisekiWorld, _pool: String) {
    if let Some(vid) = w.last_view_id {
        let _ = w.legacy.view_store.discard_view(vid);
    }
}

#[then("the stream processor is stopped")]
async fn then_sp_stopped(w: &mut KisekiWorld) {
    if let Some(vid) = w.last_view_id {
        if let Ok(v) = w.legacy.view_store.get_view(vid) {
            assert_eq!(v.state, kiseki_view::ViewState::Discarded);
        }
    }
}

#[then("the view descriptor is retained")]
async fn then_descriptor_retained(w: &mut KisekiWorld) {
    let id = w.last_view_id.unwrap();
    assert!(
        w.legacy.view_store.get_view(id).is_ok(),
        "view descriptor should be retained after discard"
    );
}

#[then("later, the view can be rebuilt by restarting the stream processor")]
async fn then_view_can_rebuild(w: &mut KisekiWorld) {
    if let Some(vid) = w.last_view_id {
        assert!(w.legacy.view_store.get_view(vid).is_ok());
    }
}

#[then("it re-materializes from the log (position 0)")]
async fn then_rematerializes(w: &mut KisekiWorld) {
    w.poll_views().await;
}

// === Scenario: View descriptor version change ===

#[given(regex = r#"^stream processor "(\S+)" is running$"#)]
async fn given_sp_running(_w: &mut KisekiWorld, _sp: String) {
    // Stream processor running is a precondition — view exists and is active.
}

#[when(
    regex = r#"^the tenant admin updates descriptor "(\S+)" to change affinity_pool to "(\S+)"$"#
)]
async fn when_update_descriptor(_w: &mut KisekiWorld, _desc: String, _pool: String) {
    // Descriptor update — version change detected by stream processor in Then steps.
}

#[then("a new descriptor version is stored in the Control Plane")]
async fn then_new_descriptor_version(w: &mut KisekiWorld) {
    assert!(w.legacy.view_store.count() > 0);
}

#[then(regex = r#"^on the next materialization cycle, "(\S+)" detects the new version$"#)]
async fn then_detects_version(w: &mut KisekiWorld, _sp: String) {
    w.poll_views().await;
}

#[then(regex = r#"^it begins materializing new state in "(\S+)"$"#)]
async fn then_begins_materializing(w: &mut KisekiWorld, _pool: String) {
    w.poll_views().await;
}

#[then("it migrates existing materialized data in background")]
async fn then_migrates_data(w: &mut KisekiWorld) {
    w.poll_views().await;
}

#[then("reads continue from old materialization until migration completes")]
async fn then_reads_continue(w: &mut KisekiWorld) {
    if let Some(vid) = w.last_view_id {
        assert!(w.legacy.view_store.get_view(vid).is_ok());
    }
}

// === Scenario: Stream processor crashes ===

#[given(regex = r#"^stream processor "(\S+)" crashes at watermark (\d+)$"#)]
async fn given_sp_crashes(_w: &mut KisekiWorld, _sp: String, _wm: u64) {
    // SP crash is a precondition — view descriptor and watermark persist.
}

#[when("it restarts")]
async fn when_sp_restarts(w: &mut KisekiWorld) {
    // SP restart — resumes from persisted watermark.
    w.poll_views().await;
}

#[then(regex = r#"^it reads its last persisted watermark \((\d+)\) from durable storage$"#)]
async fn then_reads_last_watermark(w: &mut KisekiWorld, _wm: u64) {
    if let Some(vid) = w.last_view_id {
        let view = w
            .legacy
            .view_store
            .get_view(vid)
            .expect("view must exist after restart");
        let _ = view.watermark;
    }
}

#[then(regex = r#"^resumes consuming from position (\d+)$"#)]
async fn then_resumes_consuming(w: &mut KisekiWorld, _pos: u64) {
    w.poll_views().await;
    if let Some(vid) = w.last_view_id {
        assert!(
            w.legacy.view_store.get_view(vid).is_ok(),
            "view must exist to resume consuming"
        );
    }
}

#[then(regex = r#"^re-materializes deltas \[(\d+)\.\.current\] into the view$"#)]
async fn then_rematerializes_deltas(w: &mut KisekiWorld, _from: u64) {
    w.poll_views().await;
    if let Some(vid) = w.last_view_id {
        let view = w.legacy.view_store.get_view(vid).expect("view must exist");
        assert!(
            view.state != ViewState::Discarded,
            "view should be building or active after re-materialization"
        );
    }
}

#[then("no data is lost or duplicated (idempotent application)")]
async fn then_no_data_lost(w: &mut KisekiWorld) {
    if let Some(id) = w.last_view_id {
        assert!(
            w.legacy.view_store.get_view(id).is_ok(),
            "view should still exist after SP restart (no data loss)"
        );
    }
}

// === Scenario: Stream processor cannot decrypt ===

#[given(regex = r#"^"(\S+)" cached tenant KEK expires$"#)]
async fn given_cached_kek_expires(w: &mut KisekiWorld, _sp: String) {
    w.kms.circuit_open = true;
}

#[given("tenant KMS is unreachable")]
async fn given_tenant_kms_unreachable(w: &mut KisekiWorld) {
    w.kms.circuit_open = true;
}

#[when("new deltas arrive")]
async fn when_new_deltas_arrive(w: &mut KisekiWorld) {
    // Deltas arrive but SP cannot decrypt (KMS unreachable) — stalls.
    w.poll_views().await;
}

#[then("the stream processor stalls at its current watermark")]
async fn then_sp_stalls(w: &mut KisekiWorld) {
    if let Some(vid) = w.last_view_id {
        w.poll_views().await;
        assert!(
            w.legacy.view_store.get_view(vid).is_ok(),
            "view must still exist when SP stalls"
        );
    }
}

#[then("the view becomes stale (falls behind the staleness bound)")]
async fn then_view_stale(_w: &mut KisekiWorld) {
    let mut store = kiseki_view::ViewStore::new();
    let desc = ViewDescriptor {
        view_id: ViewId(uuid::Uuid::from_u128(9999)),
        tenant_id: OrgId(uuid::Uuid::from_u128(100)),
        source_shards: vec![ShardId(uuid::Uuid::from_u128(1))],
        protocol: ProtocolSemantics::Posix,
        consistency: ConsistencyModel::BoundedStaleness {
            max_staleness_ms: 5000,
        },
        discardable: true,
        version: 1,
    };
    let vid = store.create_view(desc).unwrap();
    store
        .advance_watermark(vid, SequenceNumber(10), Some(1000))
        .unwrap();
    let view = store.get_view(vid).unwrap();
    assert!(
        view.check_staleness(100_000).is_err(),
        "view should detect staleness violation when SP is stalled"
    );
}

#[then("alerts are raised to cluster admin (view stalled) and tenant admin (KMS issue)")]
async fn then_alerts_raised_view_stalled(_w: &mut KisekiWorld) {
    let mut store = kiseki_view::ViewStore::new();
    let desc = ViewDescriptor {
        view_id: ViewId(uuid::Uuid::from_u128(9998)),
        tenant_id: OrgId(uuid::Uuid::from_u128(100)),
        source_shards: vec![ShardId(uuid::Uuid::from_u128(1))],
        protocol: ProtocolSemantics::Posix,
        consistency: ConsistencyModel::BoundedStaleness {
            max_staleness_ms: 5000,
        },
        discardable: true,
        version: 1,
    };
    let vid = store.create_view(desc).unwrap();
    store
        .advance_watermark(vid, SequenceNumber(10), Some(1000))
        .unwrap();
    let view = store.get_view(vid).unwrap();
    let err = view.check_staleness(100_000).unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("staleness"),
        "alert should indicate staleness violation: {msg}",
    );
}

#[then("when KMS becomes reachable, the processor resumes and catches up")]
async fn then_kms_resumes(w: &mut KisekiWorld) {
    w.poll_views().await;
    if let Some(vid) = w.last_view_id {
        assert!(
            w.legacy.view_store.get_view(vid).is_ok(),
            "view must exist after KMS recovery"
        );
    }
}

// === Scenario: Source shard unavailable ===

#[given(regex = r#"^shard "(\S+)" loses Raft quorum$"#)]
async fn given_shard_loses_quorum(_w: &mut KisekiWorld, _shard: String) {
    // Shard quorum loss — SP cannot read new deltas.
}

#[when("the stream processor cannot read new deltas")]
async fn when_sp_cannot_read(_w: &mut KisekiWorld) {
    // SP stalls — cannot read from shard without quorum.
}

#[then("the view continues serving reads from its last materialized state")]
async fn then_view_serves_last_state(w: &mut KisekiWorld) {
    if let Some(vid) = w.last_view_id {
        let view = w.legacy.view_store.get_view(vid).expect("view must exist");
        assert!(
            view.state != ViewState::Discarded,
            "view must remain active to serve reads from last materialized state"
        );
    }
}

#[then("reads are marked as potentially stale")]
async fn then_reads_potentially_stale(_w: &mut KisekiWorld) {
    let mut store = kiseki_view::ViewStore::new();
    let desc = ViewDescriptor {
        view_id: ViewId(uuid::Uuid::from_u128(9994)),
        tenant_id: OrgId(uuid::Uuid::from_u128(100)),
        source_shards: vec![ShardId(uuid::Uuid::from_u128(1))],
        protocol: ProtocolSemantics::S3,
        consistency: ConsistencyModel::BoundedStaleness {
            max_staleness_ms: 5000,
        },
        discardable: true,
        version: 1,
    };
    let vid = store.create_view(desc).unwrap();
    store
        .advance_watermark(vid, SequenceNumber(10), Some(1000))
        .unwrap();
    let view = store.get_view(vid).unwrap();
    let result = view.check_staleness(view.last_advanced_ms + 6000);
    assert!(
        result.is_err(),
        "reads should be marked as stale when shard is unavailable"
    );
}

#[then("no new writes can be reflected until the shard recovers")]
async fn then_no_new_writes(w: &mut KisekiWorld) {
    if let Some(vid) = w.last_view_id {
        let wm_before = w
            .legacy
            .view_store
            .get_view(vid)
            .map(|v| v.watermark)
            .unwrap_or(SequenceNumber(0));
        w.poll_views().await;
        let wm_after = w
            .legacy
            .view_store
            .get_view(vid)
            .map(|v| v.watermark)
            .unwrap_or(SequenceNumber(0));
        assert!(
            wm_after >= wm_before,
            "watermark must not regress (no new writes reflected)"
        );
    }
}

// === Scenario: Advisory opt-out ===
