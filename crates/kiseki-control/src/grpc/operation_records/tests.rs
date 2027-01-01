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

/// Stands for the beginning if the receiver takes events.
const EVENTS: u64 = 77;

#[tonic::async_trait]
impl RecordsReader for Reader {
    async fn read(&self, tenant: OrgId, from_ms: u64, to_ms: u64) -> Result<Parts, Status> {
        self.0.lock().unwrap().push((tenant, from_ms, to_ms));
        Ok(Box::pin(tonic::codegen::tokio_stream::empty()))
    }

    async fn fetch(&self, tenant: OrgId, events: bool) -> Result<Parts, Status> {
        self.read(tenant, if events { EVENTS } else { 0 }, 0).await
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

/// Keeps what it is told.
#[derive(Default)]
struct Keeper {
    limits: Mutex<Vec<RecordLimits>>,
    holds: Mutex<Vec<(OrgId, RecordHolder, bool)>>,
    says_nothing: std::sync::atomic::AtomicBool,
    pipeline: Mutex<Vec<bool>>,
    /// When its receiver came last.
    last_ms: std::sync::atomic::AtomicU64,
    given_up: Mutex<Vec<(OrgId, NodeId, Uuid)>>,
    confirmed: Mutex<Vec<(OrgId, u64, String)>>,
}

#[tonic::async_trait]
impl RecordsKeeper for Keeper {
    async fn limits(&self) -> Result<Vec<RecordLimits>, Status> {
        Ok(self.limits.lock().unwrap().clone())
    }

    async fn set_limits(&self, to: RecordLimits) -> Result<(), Status> {
        self.limits.lock().unwrap().push(to);
        Ok(())
    }

    async fn held(&self, tenant: OrgId) -> Result<pb::RecordHold, Status> {
        if self.says_nothing.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Status::unavailable("away"));
        }
        let holds = self.holds.lock().unwrap();
        let by = |by| holds.contains(&(tenant, by, true)).then_some(1);
        Ok(pb::RecordHold {
            by_tenant_ms: by(RecordHolder::Tenant),
            by_cluster_ms: by(RecordHolder::Cluster),
            from_ms: 7,
        })
    }

    async fn hold(&self, tenant: OrgId, by: RecordHolder, on: bool) -> Result<(), Status> {
        self.holds.lock().unwrap().push((tenant, by, on));
        Ok(())
    }

    async fn pipeline(&self, tenant: OrgId) -> Result<pb::RecordPipeline, Status> {
        assert_eq!(tenant, TENANT);
        if self.says_nothing.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Status::unavailable("away"));
        }
        let on = self.pipeline.lock().unwrap().last() == Some(&true);
        Ok(pb::RecordPipeline {
            on,
            last_ms: self.last_ms.load(Ordering::SeqCst),
            last_by: "CN=r".into(),
            ..pb::RecordPipeline::default()
        })
    }

    async fn set_pipeline(&self, tenant: OrgId, on: bool) -> Result<(), Status> {
        assert_eq!(tenant, TENANT);
        self.pipeline.lock().unwrap().push(on);
        Ok(())
    }

    async fn confirm(
        &self,
        tenant: OrgId,
        fetched: Vec<pb::RecordsFetched>,
        events: Option<pb::EventsFetched>,
        by: String,
    ) -> Result<(Vec<u64>, bool), Status> {
        let mut all = self.confirmed.lock().unwrap();
        all.extend(fetched.iter().map(|f| (tenant, f.node_id, by.clone())));
        Ok((vec![3], events.is_some_and(|e| e.last == 9)))
    }

    async fn give_up(&self, tenant: OrgId, node: NodeId, segment: Uuid) -> Result<(), Status> {
        let mut all = self.given_up.lock().unwrap();
        all.push((tenant, node, segment));
        Ok(())
    }

    async fn waiting(&self) -> Result<Vec<pb::list_waiting_records_response::Waiting>, Status> {
        Ok(vec![pb::list_waiting_records_response::Waiting::default()])
    }
}

fn kept_by(kept: Kept) -> (ControlGrpc, Arc<Trail>, Arc<Keeper>) {
    let (svc, trail, _) = with(kept);
    let keeper = Arc::new(Keeper::default());
    let svc = svc.with_records_keeper(Arc::clone(&keeper) as _);
    (svc, trail, keeper)
}

const LIMITS: RecordLimits = RecordLimits {
    node: Some(NodeId(3)),
    kept_ms: Some(86_400_000),
    share_ppm: None,
    events_kept_ms: None,
};

fn limits() -> pb::SetRecordLimitsRequest {
    let limits = pb::RecordLimits {
        node_id: Some(3),
        kept_ms: Some(86_400_000),
        share_ppm: None,
        events_kept_ms: None,
    };
    pb::SetRecordLimitsRequest {
        limits: Some(limits),
    }
}

/// `I-A8`, `I-A7`: how long records are kept is the cluster's, and a tenant's admin, who may be
/// whom they are about, has nothing to say there.
#[tokio::test]
async fn a_cluster_admin_sets_the_limits_with_a_record() {
    let (svc, trail, keeper) = kept_by(Kept::default());
    for role in [
        CallerRole::Tenant(TENANT),
        CallerRole::Sre,
        CallerRole::Unknown,
    ] {
        let set = svc.set_record_limits(by(role, "x", limits())).await;
        assert_eq!(set.unwrap_err().code(), Code::PermissionDenied);
        let shown = by(role, "x", pb::GetRecordLimitsRequest {});
        let shown = svc.get_record_limits(shown).await;
        assert_eq!(shown.unwrap_err().code(), Code::PermissionDenied);
    }
    let root = CallerRole::ClusterAdmin;
    let nothing = pb::SetRecordLimitsRequest::default();
    let refused = svc.set_record_limits(by(root, "CN=root", nothing)).await;
    assert_eq!(refused.unwrap_err().code(), Code::InvalidArgument);
    assert!(keeper.limits.lock().unwrap().is_empty());
    assert!(trail.seen.lock().unwrap().is_empty());

    let set = svc.set_record_limits(by(root, "CN=root", limits())).await;
    set.unwrap();
    assert_eq!(*keeper.limits.lock().unwrap(), [LIMITS]);
    let recorded = ControlAuditAction::ChangeRecordLimits(LIMITS);
    assert_eq!(trail.one("CN=root"), recorded);
    let shown = by(root, "CN=root", pb::GetRecordLimitsRequest {});
    let shown = svc.get_record_limits(shown).await.unwrap().into_inner();
    assert_eq!(shown.limits, [limits().limits.unwrap()]);
}

/// By itself: else half of a request could be carried out.
#[tokio::test]
async fn how_long_events_are_kept_is_set_by_itself() {
    let (svc, trail, keeper) = kept_by(Kept::default());
    let events = pb::RecordLimits {
        events_kept_ms: Some(400 * 86_400_000),
        ..Default::default()
    };
    let set = |limits: pb::RecordLimits| {
        let limits = Some(limits);
        let ask = pb::SetRecordLimitsRequest { limits };
        svc.set_record_limits(by(CallerRole::ClusterAdmin, "CN=root", ask))
    };
    for with in [
        pb::RecordLimits {
            node_id: Some(3),
            ..events
        },
        pb::RecordLimits {
            kept_ms: Some(86_400_000),
            ..events
        },
        pb::RecordLimits {
            share_ppm: Some(1000),
            ..events
        },
    ] {
        assert_eq!(set(with).await.unwrap_err().code(), Code::InvalidArgument);
    }
    assert!(keeper.limits.lock().unwrap().is_empty());
    set(events).await.unwrap();
    let to = RecordLimits {
        events_kept_ms: events.events_kept_ms,
        ..RecordLimits::default()
    };
    assert_eq!(*keeper.limits.lock().unwrap(), [to]);
    let recorded = ControlAuditAction::ChangeRecordLimits(to);
    assert_eq!(trail.one("CN=root"), recorded);
    let shown = by(
        CallerRole::ClusterAdmin,
        "CN=root",
        pb::GetRecordLimitsRequest {},
    );
    let shown = svc.get_record_limits(shown).await.unwrap().into_inner();
    assert_eq!(shown.limits, [events]);
}

fn hold(tenant: Option<OrgId>, on: bool) -> pb::SetRecordHoldRequest {
    let tenant_id = tenant.map(|t| pb::OrgId {
        value: t.0.to_string(),
    });
    pb::SetRecordHoldRequest { tenant_id, on }
}

#[tokio::test]
async fn a_hold_is_set_by_either_admin_as_their_own() {
    let other = OrgId(Uuid::from_u128(77));
    for (role, actor, named, by_whom) in [
        (
            CallerRole::Tenant(TENANT),
            ADMIN,
            None,
            RecordHolder::Tenant,
        ),
        (
            CallerRole::Tenant(TENANT),
            ADMIN,
            Some(TENANT),
            RecordHolder::Tenant,
        ),
        (
            CallerRole::ClusterAdmin,
            "CN=root",
            Some(TENANT),
            RecordHolder::Cluster,
        ),
    ] {
        let (svc, trail, keeper) = kept_by(Kept::default());
        let held = svc.set_record_hold(by(role, actor, hold(named, true)));
        let held = held.await.unwrap().into_inner();
        assert_eq!(held.from_ms, 7);
        assert_eq!(
            (held.by_tenant_ms.is_some(), held.by_cluster_ms.is_some()),
            (
                by_whom == RecordHolder::Tenant,
                by_whom == RecordHolder::Cluster
            )
        );
        assert_eq!(*keeper.holds.lock().unwrap(), [(TENANT, by_whom, true)]);
        let recorded = ControlAuditAction::HoldRecords {
            tenant: TENANT,
            by: by_whom,
            on: true,
        };
        assert_eq!(trail.one(actor), recorded);
    }
    let (svc, trail, keeper) = kept_by(Kept::default());
    for (role, named, code) in [
        (
            CallerRole::Tenant(TENANT),
            Some(other),
            Code::PermissionDenied,
        ),
        (CallerRole::ClusterAdmin, None, Code::InvalidArgument),
        (
            CallerRole::ClusterAdmin,
            Some(OrgId::CLUSTER),
            Code::InvalidArgument,
        ),
        (CallerRole::Sre, Some(TENANT), Code::PermissionDenied),
        (CallerRole::Unknown, Some(TENANT), Code::PermissionDenied),
    ] {
        let set = svc.set_record_hold(by(role, "x", hold(named, false)));
        assert_eq!(set.await.unwrap_err().code(), code);
        let tenant_id = hold(named, false).tenant_id;
        let shown = by(role, "x", pb::GetRecordHoldRequest { tenant_id });
        let shown = svc.get_record_hold(shown).await;
        assert_eq!(shown.unwrap_err().code(), code);
    }
    assert!(keeper.holds.lock().unwrap().is_empty());
    assert!(trail.seen.lock().unwrap().is_empty());
}

/// Neither is done where it cannot be recorded, nor at a node that does not lead.
#[tokio::test]
async fn nothing_is_set_without_a_record() {
    let follows = Kept {
        follows: true,
        ..Kept::default()
    };
    for (kept, down) in [(follows, false), (Kept::default(), true)] {
        let (svc, trail, keeper) = kept_by(kept);
        trail.down.store(down, Ordering::SeqCst);
        let root = |body| by(CallerRole::ClusterAdmin, "CN=root", body);
        assert!(svc.set_record_limits(root(limits())).await.is_err());
        let lifted = svc.set_record_hold(admin(hold(None, false))).await;
        assert!(lifted.is_err());
        assert!(keeper.limits.lock().unwrap().is_empty());
        assert!(keeper.holds.lock().unwrap().is_empty());
    }
}

/// Whoever gets an error believes that nothing has changed, unless it says so.
#[tokio::test]
async fn an_answer_that_is_lost_does_not_hide_that_the_hold_was_lifted() {
    let (svc, _, keeper) = kept_by(Kept::default());
    let all = std::sync::atomic::Ordering::Relaxed;
    keeper.says_nothing.store(true, all);
    for (on, is) in [(true, "the hold is on"), (false, "the hold is off")] {
        let set = svc.set_record_hold(by(CallerRole::Tenant(TENANT), ADMIN, hold(None, on)));
        let error = set.await.unwrap_err();
        assert_eq!(error.code(), Code::Unavailable);
        assert!(error.message().contains(is), "{error}");
    }
}

const SEGMENT: Uuid = Uuid::from_u128(9);

fn give_up() -> pb::GiveUpRecordsRequest {
    pb::GiveUpRecordsRequest {
        node_id: 3,
        segment: SEGMENT.to_string(),
    }
}

fn confirm(count: usize) -> pb::ConfirmOperationRecordsRequest {
    let one = pb::RecordsFetched {
        node_id: 3,
        ..pb::RecordsFetched::default()
    };
    pb::ConfirmOperationRecordsRequest {
        fetched: vec![one; count],
        events: None,
    }
}

fn pipe(on: bool, whose: Option<&str>) -> pb::SetRecordPipelineRequest {
    let tenant_id = whose.map(|value| pb::OrgId {
        value: value.into(),
    });
    pb::SetRecordPipelineRequest { on, tenant_id }
}

/// `I-A8`, `I-A7`: with the pipeline on, a record stays until the receiver has it. To turn it off, or to go on
/// without some, lets records go that nobody had: that is on record.
#[tokio::test]
async fn the_tenants_admin_has_the_pipeline_with_a_record() {
    let (svc, trail, keeper) = kept_by(Kept::default());
    for on in [true, false] {
        let set = svc.set_record_pipeline(admin(pipe(on, None)));
        assert_eq!(set.await.unwrap().into_inner().on, on);
        let recorded = ControlAuditAction::SetRecordPipeline { tenant: TENANT, on };
        assert_eq!(trail.one(ADMIN), recorded);
        trail.seen.lock().unwrap().clear();
    }
    assert_eq!(*keeper.pipeline.lock().unwrap(), [true, false]);
    svc.give_up_records(admin(give_up())).await.unwrap();
    let of = (TENANT, NodeId(3), SEGMENT);
    assert_eq!(*keeper.given_up.lock().unwrap(), [of]);
    let recorded = ControlAuditAction::GiveUpRecords {
        tenant: TENANT,
        node: NodeId(3),
        segment: SEGMENT,
    };
    assert_eq!(trail.one(ADMIN), recorded);
    trail.seen.lock().unwrap().clear();
    let wrong = pb::GiveUpRecordsRequest {
        segment: "x".into(),
        ..give_up()
    };
    let refused = svc.give_up_records(admin(wrong)).await.unwrap_err();
    assert_eq!(refused.code(), Code::InvalidArgument);

    // One a minute has no record of its own, but the pipeline knows who it was.
    let holds = svc.confirm_operation_records(admin(confirm(1))).await;
    assert_eq!(holds.unwrap().into_inner().node_ids, [3]);
    let by = (TENANT, 3, ADMIN.to_owned());
    assert_eq!(*keeper.confirmed.lock().unwrap(), [by]);
    assert!(trail.seen.lock().unwrap().is_empty());
    let events = |last| pb::ConfirmOperationRecordsRequest {
        events: Some(pb::EventsFetched { pipeline: 1, last }),
        ..confirm(1)
    };
    for (last, holds) in [(9, true), (8, false)] {
        let answer = svc.confirm_operation_records(admin(events(last))).await;
        assert_eq!(answer.unwrap().into_inner().events, holds);
    }
    let many = svc.confirm_operation_records(admin(confirm(FETCHED_MAX + 1)));
    assert_eq!(many.await.unwrap_err().code(), Code::InvalidArgument);

    // What was done is said, also if nobody can tell the rest.
    keeper
        .says_nothing
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let off = svc.set_record_pipeline(admin(pipe(false, None)));
    let error = off.await.unwrap_err();
    assert!(error.message().contains("the pipeline is off"), "{error}");
}

/// Says of the key of [`TENANT`] what it is told, and counts how often it was asked.
struct Keys(Mutex<(Option<bool>, usize)>);

#[tonic::async_trait]
impl crate::operation_records::DestroyedKeys for Keys {
    async fn is_destroyed(&self, tenant: OrgId) -> Result<bool, Status> {
        assert_eq!(tenant, TENANT);
        let mut state = self.0.lock().unwrap();
        state.1 += 1;
        state.0.ok_or_else(|| Status::unavailable("away"))
    }
}

/// `I-T4` (the owner's decision, 2027-01-01): a cluster admin ends the pipeline of a tenant whose key is
/// destroyed, on record, and of no other. They turn none on.
#[tokio::test]
async fn a_cluster_admin_ends_the_pipeline_of_a_tenant_that_is_gone() {
    let whose = TENANT.0.to_string();
    let cluster = |on, whose: Option<&str>| by(CallerRole::ClusterAdmin, "CN=op", pipe(on, whose));
    let (svc, trail, keeper) = kept_by(Kept::default());
    svc.set_record_pipeline(admin(pipe(true, None)))
        .await
        .unwrap();
    trail.seen.lock().unwrap().clear();
    // A server without tenant keys cannot tell.
    let refused = svc.set_record_pipeline(cluster(false, Some(&whose))).await;
    assert_eq!(refused.unwrap_err().code(), Code::Unimplemented);

    let keys = Arc::new(Keys(Mutex::default()));
    let svc = svc.with_destroyed_keys(Arc::clone(&keys) as _);
    for (says, code) in [
        (None, Code::Unavailable),
        (Some(false), Code::FailedPrecondition),
    ] {
        keys.0.lock().unwrap().0 = says;
        let refused = svc.set_record_pipeline(cluster(false, Some(&whose))).await;
        assert_eq!(refused.unwrap_err().code(), code);
    }
    keys.0.lock().unwrap().0 = Some(true);
    // Its receiver came a day ago, or in the future of this node's clock.
    for last in [now_ms() - 86_400_000, now_ms() + 86_400_000] {
        keeper.last_ms.store(last, Ordering::SeqCst);
        let refused = svc.set_record_pipeline(cluster(false, Some(&whose))).await;
        let refused = refused.unwrap_err();
        assert!(
            refused.message().contains("in the last 7 days"),
            "{refused}"
        );
    }
    let long_ago = now_ms() - 8 * 86_400_000;
    keeper.last_ms.store(long_ago, Ordering::SeqCst);
    let everybody = uuid::Uuid::max().to_string();
    for (on, named, code) in [
        (true, Some(whose.as_str()), Code::PermissionDenied),
        (false, None, Code::InvalidArgument),
        (false, Some("x"), Code::InvalidArgument),
        (false, Some(everybody.as_str()), Code::InvalidArgument),
    ] {
        let refused = svc.set_record_pipeline(cluster(on, named)).await;
        assert_eq!(refused.unwrap_err().code(), code, "{on} {named:?}");
    }
    assert_eq!(*keeper.pipeline.lock().unwrap(), [true]);
    assert!(trail.seen.lock().unwrap().is_empty());

    let off = svc.set_record_pipeline(cluster(false, Some(&whose))).await;
    assert_eq!(off.unwrap().into_inner(), pb::RecordPipeline::default());
    assert_eq!(*keeper.pipeline.lock().unwrap(), [true, false]);
    let recorded = ControlAuditAction::SetRecordPipeline {
        tenant: TENANT,
        on: false,
    };
    assert_eq!(trail.one("CN=op"), recorded);
    // Where there is none nobody asks for a key, which could make one.
    let asked = keys.0.lock().unwrap().1;
    let refused = svc.set_record_pipeline(cluster(false, Some(&whose))).await;
    assert_eq!(refused.unwrap_err().code(), Code::FailedPrecondition);
    assert_eq!(keys.0.lock().unwrap().1, asked);

    // A tenant's admin may name the own tenant, and no other.
    let on = svc
        .set_record_pipeline(admin(pipe(true, Some(&whose))))
        .await;
    assert!(on.unwrap().into_inner().on);
    let other = uuid::Uuid::from_u128(0xbad).to_string();
    let refused = svc.set_record_pipeline(admin(pipe(false, Some(&other))));
    assert_eq!(refused.await.unwrap_err().code(), Code::PermissionDenied);
}

/// `I-Auth6`: the receiver's own certificate fetches, confirms and looks, and that is all.
#[tokio::test]
async fn the_receiver_has_what_it_needs_and_nothing_else() {
    fn as_receiver<T>(ask: T) -> Request<T> {
        by(CallerRole::AuditReceiver(TENANT), "CN=r", ask)
    }
    let (svc, trail, keeper) = kept_by(Kept::default());
    let reader = Arc::new(Reader(Mutex::default()));
    let svc = svc.with_records_reader(Arc::clone(&reader) as _);
    let ask = pb::FetchOperationRecordsRequest { events: true };
    assert!(svc.fetch_operation_records(as_receiver(ask)).await.is_ok());
    assert_eq!(*reader.0.lock().unwrap(), [(TENANT, EVENTS, 0)]);
    let holds = svc.confirm_operation_records(as_receiver(confirm(1))).await;
    assert_eq!(holds.unwrap().into_inner().node_ids, [3]);
    let who = (TENANT, 3, "CN=r".to_owned());
    assert_eq!(*keeper.confirmed.lock().unwrap(), [who]);
    let look = pb::GetRecordPipelineRequest {};
    assert!(svc.get_record_pipeline(as_receiver(look)).await.is_ok());

    let own = Some(pb::OrgId {
        value: TENANT.0.to_string(),
    });
    let hold = pb::SetRecordHoldRequest {
        tenant_id: own.clone(),
        on: false,
    };
    let whether = pb::GetRecordHoldRequest { tenant_id: own };
    let read = pb::ReadOperationRecordsRequest {
        from_ms: 1,
        to_ms: 2,
    };
    let codes = [
        svc.set_record_pipeline(as_receiver(pipe(false, None)))
            .await
            .err(),
        svc.give_up_records(as_receiver(give_up())).await.err(),
        svc.read_operation_records(as_receiver(read)).await.err(),
        svc.set_record_hold(as_receiver(hold)).await.err(),
        svc.get_record_hold(as_receiver(whether)).await.err(),
        svc.get_operation_records(as_receiver(pb::GetOperationRecordsRequest {}))
            .await
            .err(),
        svc.list_waiting_records(as_receiver(pb::ListWaitingRecordsRequest {}))
            .await
            .err(),
    ];
    for refused in codes {
        assert_eq!(refused.unwrap().code(), Code::PermissionDenied);
    }
    assert!(keeper.pipeline.lock().unwrap().is_empty());
    assert!(trail.seen.lock().unwrap().is_empty());
}

/// `I-T4`: a cluster admin cannot end it while the tenant is there, nor get a tenant's records by it. They see for
/// whom something waits.
#[tokio::test]
async fn nobody_else_has_a_tenants_pipeline() {
    let (svc, trail, keeper) = kept_by(Kept::default());
    let reader = Arc::new(Reader(Mutex::default()));
    let svc = svc.with_records_reader(Arc::clone(&reader) as _);
    for role in [
        CallerRole::ClusterAdmin,
        CallerRole::Sre,
        CallerRole::Unknown,
    ] {
        let codes = [
            svc.get_record_pipeline(by(role, "x", pb::GetRecordPipelineRequest {}))
                .await
                .err(),
            svc.set_record_pipeline(by(role, "x", pipe(true, Some(&TENANT.0.to_string()))))
                .await
                .err(),
            if role == CallerRole::ClusterAdmin {
                Some(Status::permission_denied(
                    "as far as the test before this one says",
                ))
            } else {
                svc.set_record_pipeline(by(role, "x", pipe(false, None)))
                    .await
                    .err()
            },
            svc.confirm_operation_records(by(role, "x", confirm(1)))
                .await
                .err(),
            svc.give_up_records(by(role, "x", give_up())).await.err(),
            svc.fetch_operation_records(by(role, "x", pb::FetchOperationRecordsRequest::default()))
                .await
                .err(),
        ];
        for refused in codes {
            assert_eq!(refused.unwrap().code(), Code::PermissionDenied, "{role:?}");
        }
    }
    assert!(keeper.pipeline.lock().unwrap().is_empty());
    assert!(keeper.confirmed.lock().unwrap().is_empty());
    assert!(keeper.given_up.lock().unwrap().is_empty());
    assert!(reader.0.lock().unwrap().is_empty());
    assert!(trail.seen.lock().unwrap().is_empty());
    let ask = pb::FetchOperationRecordsRequest::default();
    assert!(svc.fetch_operation_records(admin(ask)).await.is_ok());
    let ask = pb::FetchOperationRecordsRequest { events: true };
    assert!(svc.fetch_operation_records(admin(ask)).await.is_ok());
    let asked = [(TENANT, 0, 0), (TENANT, EVENTS, 0)];
    assert_eq!(*reader.0.lock().unwrap(), asked);

    let waiting = |role| by(role, "x", pb::ListWaitingRecordsRequest {});
    let refused = svc
        .list_waiting_records(waiting(CallerRole::Tenant(TENANT)))
        .await;
    assert_eq!(refused.unwrap_err().code(), Code::PermissionDenied);
    let all = svc
        .list_waiting_records(waiting(CallerRole::ClusterAdmin))
        .await;
    assert_eq!(all.unwrap().into_inner().waiting.len(), 1);
}

#[tokio::test]
async fn nothing_leaves_a_pipeline_without_a_record() {
    let follows = Kept {
        follows: true,
        ..Kept::default()
    };
    for (kept, down) in [(follows, false), (Kept::default(), true)] {
        let (svc, trail, keeper) = kept_by(kept);
        trail.down.store(down, Ordering::SeqCst);
        let off = pipe(false, None);
        assert!(svc.set_record_pipeline(admin(off)).await.is_err());
        assert!(svc.give_up_records(admin(give_up())).await.is_err());
        assert!(keeper.pipeline.lock().unwrap().is_empty());
        assert!(keeper.given_up.lock().unwrap().is_empty());
    }
}
