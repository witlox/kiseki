use std::sync::atomic::Ordering;
use std::sync::Mutex;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_proto::v1::control_service_server::ControlService as _;
use pb::set_operation_records_request::{ReadsIn, What};
use tonic::Code;
use uuid::Uuid;

use super::super::authz::CallerRole;
use super::super::control_service::action_audit_tests::{by, fixture, Trail, TENANT};
use super::*;
use crate::operation_records::{RecordsReader, RecordsSettings};

const ADMIN: &str = "tenant t admin CN=bob";
const NS: NamespaceId = NamespaceId(Uuid::from_u128(5));

/// The switches, for one tenant that has one namespace.
#[derive(Default)]
struct Kept {
    follows: bool,
    turned: Mutex<Vec<RecordsChange>>,
}

#[tonic::async_trait]
impl RecordsRegistry for Kept {
    async fn ready(&self) -> Result<(), Status> {
        let not_leader = || Status::failed_precondition(crate::access_keys::NOT_LEADER);
        (!self.follows).then_some(()).ok_or_else(not_leader)
    }

    async fn settings(&self, tenant: OrgId) -> Result<RecordsSettings, Status> {
        assert_eq!(tenant, TENANT);
        Ok(RecordsSettings {
            first: true,
            reads: false,
            reads_in: vec![NS],
            hipaa: true,
        })
    }

    async fn change(&self, tenant: OrgId, change: RecordsChange) -> Result<(), Status> {
        assert_eq!(tenant, TENANT);
        self.turned.lock().unwrap().push(change);
        Ok(())
    }
}

fn with(kept: Kept) -> (ControlGrpc, Arc<Trail>, Arc<Kept>) {
    let (svc, trail) = fixture();
    let kept = Arc::new(kept);
    let svc = svc.with_operation_records(Arc::clone(&kept) as _);
    (svc, trail, kept)
}

fn admin<T>(body: T) -> Request<T> {
    by(CallerRole::Tenant(TENANT), ADMIN, body)
}

fn turn(what: What) -> pb::SetOperationRecordsRequest {
    pb::SetOperationRecordsRequest { what: Some(what) }
}

fn in_the_namespace(on: bool) -> What {
    let value = NS.0.to_string();
    let namespace_id = Some(pb::NamespaceId { value });
    What::ReadsIn(ReadsIn { namespace_id, on })
}

/// `I-A7`: to turn a switch is a policy change of the tenant, and says which and how.
#[tokio::test]
async fn a_switch_is_turned_with_a_record() {
    for (what, change) in [
        (What::First(true), RecordsChange::First(true)),
        (What::Reads(true), RecordsChange::Reads(true)),
        (What::Reads(false), RecordsChange::Reads(false)),
        (in_the_namespace(true), RecordsChange::ReadsIn(NS, true)),
        (in_the_namespace(false), RecordsChange::ReadsIn(NS, false)),
    ] {
        let (svc, trail, kept) = with(Kept::default());
        svc.set_operation_records(admin(turn(what))).await.unwrap();
        assert_eq!(*kept.turned.lock().unwrap(), [change]);
        let tenant = TENANT;
        let recorded = ControlAuditAction::ChangeOperationRecords { tenant, change };
        assert_eq!(trail.one(ADMIN), recorded);
    }
    let (svc, _, kept) = with(Kept::default());
    let nothing = pb::SetOperationRecordsRequest { what: None };
    let refused = svc.set_operation_records(admin(nothing)).await;
    assert_eq!(refused.unwrap_err().code(), Code::InvalidArgument);
    assert_eq!(*kept.turned.lock().unwrap(), []);
}

#[tokio::test]
async fn what_holds_is_shown() {
    let (svc, _, _) = with(Kept::default());
    let shown = svc.get_operation_records(admin(pb::GetOperationRecordsRequest {}));
    let value = NS.0.to_string();
    let want = pb::GetOperationRecordsResponse {
        first: true,
        reads: false,
        reads_in: vec![pb::NamespaceId { value }],
        hipaa: true,
    };
    assert_eq!(shown.await.unwrap().into_inner(), want);
}

/// Neither a cluster admin nor somebody without a certificate has to do with them, and a node
/// that does not lead turns nothing.
#[tokio::test]
async fn only_the_tenants_admin_turns_one_and_only_at_the_leader() {
    let (svc, _, kept) = with(Kept::default());
    for role in [
        CallerRole::ClusterAdmin,
        CallerRole::Sre,
        CallerRole::Unknown,
    ] {
        let shown = by(role, "x", pb::GetOperationRecordsRequest {});
        let shown = svc.get_operation_records(shown).await;
        assert_eq!(shown.unwrap_err().code(), Code::PermissionDenied);
        let off = by(role, "x", turn(What::First(false)));
        let off = svc.set_operation_records(off).await;
        assert_eq!(off.unwrap_err().code(), Code::PermissionDenied);
    }
    assert_eq!(*kept.turned.lock().unwrap(), []);

    let follows = Kept {
        follows: true,
        ..Kept::default()
    };
    let (svc, trail, kept) = with(follows);
    let asked = svc.set_operation_records(admin(turn(What::First(true))));
    let refused = asked.await.unwrap_err();
    assert_eq!(refused.message(), crate::access_keys::NOT_LEADER);
    assert_eq!(*kept.turned.lock().unwrap(), []);
    assert!(trail.seen.lock().unwrap().is_empty());

    // Nor does one that cannot record it.
    let (svc, trail, kept) = with(Kept::default());
    trail.down.store(true, Ordering::SeqCst);
    let asked = svc.set_operation_records(admin(turn(What::First(false))));
    assert_eq!(asked.await.unwrap_err().code(), Code::Unavailable);
    assert_eq!(*kept.turned.lock().unwrap(), []);
}

/// Gives back whom and what it was asked.
struct Reader(Mutex<Vec<(OrgId, u64, u64)>>);

#[tonic::async_trait]
impl RecordsReader for Reader {
    async fn read(&self, tenant: OrgId, from_ms: u64, to_ms: u64) -> Result<Parts, Status> {
        self.0.lock().unwrap().push((tenant, from_ms, to_ms));
        Ok(Box::pin(tonic::codegen::tokio_stream::empty()))
    }
}

/// `I-A2`: the records are the tenant's. An operator, who can read them nowhere else, does not
/// get them here either.
#[tokio::test]
async fn only_the_tenants_admin_reads_its_records() {
    let (svc, trail) = fixture();
    let ask = |from_ms, to_ms| pb::ReadOperationRecordsRequest { from_ms, to_ms };
    let none = svc.read_operation_records(admin(ask(1, 2))).await.err();
    assert_eq!(none.unwrap().code(), Code::FailedPrecondition);
    let reader = Arc::new(Reader(Mutex::default()));
    let svc = svc.with_records_reader(Arc::clone(&reader) as _);
    for role in [
        CallerRole::ClusterAdmin,
        CallerRole::Sre,
        CallerRole::Unknown,
    ] {
        let asked = by(role, "CN=eve", ask(1, 2));
        let refused = svc.read_operation_records(asked).await.err().unwrap();
        assert_eq!(refused.code(), Code::PermissionDenied);
    }
    assert!(reader.0.lock().unwrap().is_empty());
    for (from, to) in [(1, 2), (3, 0)] {
        assert!(svc
            .read_operation_records(admin(ask(from, to)))
            .await
            .is_ok());
    }
    let asked = [(TENANT, 1, 2), (TENANT, 3, u64::MAX)];
    assert_eq!(*reader.0.lock().unwrap(), asked);
    assert!(trail.seen.lock().unwrap().is_empty());
}
