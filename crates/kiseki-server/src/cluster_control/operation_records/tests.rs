use kiseki_composition::namespace::ComplianceTag::Hipaa;
use kiseki_gateway::recording::{Demand, Demands};
use openraft::storage::RaftStateMachine as _;
use openraft::RaftSnapshotBuilder as _;
use tonic::Code;

use super::super::access_keys::tests::{access_keys_from, OTHER, TENANT};
use super::super::commands::NamespaceFidelity;
use super::super::current::Current;
use super::super::state_machine::ControlStateMachine;
use super::*;
use crate::operation_records::demands::ByTheControlPlane;
use RecordsChange::{First, Reads, ReadsIn};

async fn admin() -> RecordsAdmin {
    let made = access_keys_from(Arc::default()).await;
    RecordsAdmin {
        registry: made.registry,
        store: made.store,
    }
}

fn edges(admin: &RecordsAdmin) -> ByTheControlPlane {
    ByTheControlPlane(Some(Current::watch(Arc::clone(&admin.store))))
}

async fn create(admin: &RecordsAdmin, tenant: OrgId) -> NamespaceId {
    let ns = NamespaceId(Uuid::new_v4());
    let cmd = ControlCommand::CreateNamespace {
        namespace_id: ns.0.to_string(),
        tenant_id: tenant,
        shards: Vec::new(),
        fidelity: NamespaceFidelity::default(),
    };
    admin.registry.create_namespace(cmd).await.expect("created");
    ns
}

/// `I-NG7`: what the tenant's admin turns on is what the edges ask for, and it goes off again.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_is_what_the_edges_ask_for() {
    let admin = admin().await;
    let ns = create(&admin, TENANT).await;
    let elsewhere = create(&admin, TENANT).await;
    let edges = edges(&admin);
    let demand = |first, reads| Demand { first, reads };
    let none = RecordsSettings::default();
    assert_eq!(admin.settings(TENANT).await.unwrap(), none);
    assert_eq!(edges.of(TENANT).await, demand(false, false));

    for (on, off, wanted, shown) in [
        (
            First(true),
            First(false),
            // A tenant in backpressure mode is a strict one.
            demand(true, true),
            RecordsSettings {
                first: true,
                ..none.clone()
            },
        ),
        (
            Reads(true),
            Reads(false),
            demand(false, true),
            RecordsSettings {
                reads: true,
                ..none.clone()
            },
        ),
        (
            ReadsIn(ns, true),
            ReadsIn(ns, false),
            demand(false, false),
            RecordsSettings {
                reads_in: vec![ns],
                ..none.clone()
            },
        ),
    ] {
        // Twice is once.
        admin.change(TENANT, on).await.expect("turned on");
        admin.change(TENANT, on).await.expect("turned on");
        assert_eq!(admin.settings(TENANT).await.unwrap(), shown);
        assert_eq!(edges.of(TENANT).await, wanted);
        assert_eq!(edges.reads_in(TENANT, ns).await, on == ReadsIn(ns, true));
        assert!(!edges.reads_in(TENANT, elsewhere).await);
        assert_eq!(edges.of(OTHER).await, demand(false, false));
        assert_eq!(admin.settings(OTHER).await.unwrap(), none);
        admin.change(TENANT, off).await.expect("turned off");
        assert_eq!(admin.settings(TENANT).await.unwrap(), none);
        assert_eq!(edges.of(TENANT).await, demand(false, false));
        assert!(!edges.reads_in(TENANT, ns).await);
    }
}

/// `I-T1`: nobody turns a switch for another tenant's bucket, and they are not told whether
/// there is one.
#[tokio::test(flavor = "multi_thread")]
async fn another_tenants_bucket_is_as_one_that_is_not_there() {
    let admin = admin().await;
    let theirs = create(&admin, OTHER).await;
    let refused = |ns| {
        let change = RecordsChange::ReadsIn(ns, true);
        let refused = admin.change(TENANT, change);
        async move { refused.await.unwrap_err() }
    };
    let not_there = refused(NamespaceId(Uuid::from_u128(77))).await;
    let of_another = refused(theirs).await;
    assert_eq!(of_another.code(), Code::FailedPrecondition);
    assert!(of_another.message().contains("no such namespace"));
    let what = |status: &Status| (status.code(), status.message().to_owned());
    assert_eq!(what(&of_another), what(&not_there));
    assert_eq!(
        admin.settings(OTHER).await.unwrap(),
        RecordsSettings::default()
    );
}

/// A HIPAA tag is told beside the switches, which do not turn it off.
#[tokio::test(flavor = "multi_thread")]
async fn a_tag_counts_whatever_the_switches_say() {
    let admin = admin().await;
    let tags = ControlCommand::RecordTenantTags {
        tenant_id: TENANT,
        tags: vec![Hipaa],
    };
    admin.store.submit(tags).await.expect("tagged");
    let off = RecordsChange::Reads(false);
    admin.change(TENANT, off).await.expect("turned off");
    let settings = admin.settings(TENANT).await.unwrap();
    assert!(settings.hipaa && !settings.reads);
    assert!(edges(&admin).of(TENANT).await.reads);
}

/// The rights are judged by a copy that is brought up to date first, so a request can go
/// through at a node whose copy does not have the last turn of a switch yet. Such a node records
/// everything, and first.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_cannot_tell_how_old_its_copy_is_records_everything_first() {
    let admin = admin().await;
    let ns = create(&admin, TENANT).await;
    admin.store.raft().shutdown().await.expect("shut down");
    let edges = edges(&admin);
    let strictest = Demand {
        first: true,
        reads: true,
    };
    assert_eq!(edges.of(TENANT).await, strictest);
    assert!(edges.reads_in(TENANT, ns).await);
}

/// A node that catches up by a snapshot has the switches of the others.
#[tokio::test]
async fn the_switches_are_in_a_snapshot() {
    let mut from = ControlStateMachine::new();
    let bucket = super::super::bootstrap_namespace();
    let owner = OrgId(Uuid::from_u128(1));
    for change in [First(true), Reads(true), ReadsIn(bucket, true)] {
        let tenant_id = owner;
        let cmd = ControlCommand::SetOperationRecords { tenant_id, change };
        from.apply_for_tests(&cmd).await;
    }
    let sent = from.build_snapshot().await.unwrap();
    let mut other = ControlStateMachine::new();
    let installed = other.install_snapshot(&sent.meta, sent.snapshot).await;
    installed.expect("installed");
    let all = RecordsSettings {
        first: true,
        reads: true,
        reads_in: vec![bucket],
        hipaa: false,
    };
    assert_eq!(from.records_settings(owner).await, all);
    assert_eq!(other.records_settings(owner).await, all);
}
