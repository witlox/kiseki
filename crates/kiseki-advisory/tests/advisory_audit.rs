//! I-WA8: every advisory lifecycle occurrence produces one audit record on
//! the calling tenant's audit shard, written before the occurrence takes
//! effect (`theorem.md` §4 (A) route (a)); with no audit log the operation
//! is refused, not run unaudited.

use std::sync::{Arc, OnceLock};

use kiseki_advisory::budget::BudgetConfig;
use kiseki_advisory::grpc::{AdvisoryGrpc, AuditSlot, CallerTenant};
use kiseki_audit::{AuditEventType, AuditLog, AuditOps};
use kiseki_common::ids::OrgId;
use kiseki_proto::v1::workflow_advisory_service_server::WorkflowAdvisoryService;
use kiseki_proto::v1::{
    declare_workflow_response, DeclareWorkflowRequest, EndWorkflowRequest, PhaseAdvanceRequest,
    WorkflowCorrelation,
};
use tonic::Request;

fn budget(max_workflows: u32) -> BudgetConfig {
    BudgetConfig {
        hints_per_sec: 100,
        max_concurrent_workflows: max_workflows,
        max_phases_per_workflow: 50,
    }
}

fn tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(0xA11CE))
}

fn req<T>(body: T) -> Request<T> {
    let mut r = Request::new(body);
    r.extensions_mut().insert(CallerTenant(tenant()));
    r
}

fn declare() -> DeclareWorkflowRequest {
    DeclareWorkflowRequest {
        client_id: None,
        profile: 1,
        initial_phase_id: 1,
        initial_phase_tag: "warmup".into(),
        ttl_seconds: 600,
    }
}

fn audited(max_workflows: u32) -> (AdvisoryGrpc, Arc<AuditLog>) {
    let log = Arc::new(AuditLog::new());
    let slot: AuditSlot = Arc::new(OnceLock::new());
    let _ = slot.set(Arc::clone(&log) as Arc<dyn AuditOps + Send + Sync>);
    (
        AdvisoryGrpc::new(budget(max_workflows)).with_audit_slot(slot),
        log,
    )
}

fn advisory_records(log: &AuditLog) -> Vec<(AuditEventType, String)> {
    log.tenant_export(tenant())
        .into_iter()
        .filter(|e| {
            matches!(
                e.event_type,
                AuditEventType::AdvisoryWorkflow | AuditEventType::AdvisoryBudgetExceeded
            )
        })
        .map(|e| (e.event_type, e.description.into_string()))
        .collect()
}

#[tokio::test]
async fn each_lifecycle_occurrence_is_one_record_on_the_tenants_shard() {
    let (svc, log) = audited(1);
    let resp = svc
        .declare_workflow(req(declare()))
        .await
        .expect("declare")
        .into_inner();
    let Some(declare_workflow_response::Outcome::Success(ok)) = resp.outcome else {
        panic!("declare refused: {resp:?}");
    };
    let correlation = || {
        Some(WorkflowCorrelation {
            workflow_ref: ok.workflow_ref.clone(),
            ..Default::default()
        })
    };
    svc.phase_advance(req(PhaseAdvanceRequest {
        correlation: correlation(),
        next_phase_id: 2,
        next_phase_tag: "train".into(),
    }))
    .await
    .expect("advance");
    // A regression is refused, and the refusal is recorded too.
    svc.phase_advance(req(PhaseAdvanceRequest {
        correlation: correlation(),
        next_phase_id: 1,
        next_phase_tag: "back".into(),
    }))
    .await
    .expect("refused advance answers");
    // The budget allows one workflow: a second declare is refused.
    svc.declare_workflow(req(declare()))
        .await
        .expect("second declare answers");
    svc.end_workflow(req(EndWorkflowRequest {
        correlation: correlation(),
    }))
    .await
    .expect("end");

    let recs = advisory_records(&log);
    let kinds: Vec<&str> = recs
        .iter()
        .map(|(_, d)| d.split(':').next().unwrap_or(""))
        .collect();
    assert_eq!(
        kinds,
        vec![
            "declare-workflow",
            "phase-advance",
            "phase-advance-rejected",
            "budget-exceeded",
            "end-workflow"
        ],
        "{recs:?}"
    );
    assert_eq!(recs[3].0, AuditEventType::AdvisoryBudgetExceeded);
}

#[tokio::test]
async fn with_no_audit_log_yet_a_declare_is_refused_and_declares_nothing() {
    let slot: AuditSlot = Arc::new(OnceLock::new());
    let svc = AdvisoryGrpc::new(budget(4)).with_audit_slot(slot);
    let err = svc
        .declare_workflow(req(declare()))
        .await
        .expect_err("declared with no audit log");
    assert_eq!(err.code(), tonic::Code::Unavailable);
    let table = svc.workflow_table();
    assert_eq!(
        table.lock().expect("table").active_count(),
        0,
        "the refused declare still took effect"
    );
}

/// A log that fails, or never answers, on demand: the record a lifecycle
/// call needs cannot be made.
struct Sink {
    inner: AuditLog,
    mode: std::sync::atomic::AtomicU8,
}

const OK: u8 = 0;
const FAIL: u8 = 1;
const HANG: u8 = 2;

impl AuditOps for Sink {
    fn append(&self, event: kiseki_audit::AuditEvent) {
        self.inner.append(event);
    }
    fn query(&self, q: &kiseki_audit::AuditQuery) -> Vec<kiseki_audit::AuditEvent> {
        self.inner.query(q)
    }
    fn tip(&self, t: Option<OrgId>) -> kiseki_common::ids::SequenceNumber {
        self.inner.tip(t)
    }
    fn total_events(&self) -> usize {
        self.inner.total_events()
    }
    fn tenant_export(&self, t: OrgId) -> Vec<kiseki_audit::AuditEvent> {
        self.inner.tenant_export(t)
    }
    fn append_committed<'a>(
        &'a self,
        event: kiseki_audit::AuditEvent,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), kiseki_audit::AuditError>> + Send + 'a>,
    > {
        match self.mode.load(std::sync::atomic::Ordering::SeqCst) {
            FAIL => Box::pin(std::future::ready(Err(
                kiseki_audit::AuditError::Unavailable,
            ))),
            HANG => Box::pin(std::future::pending()),
            _ => {
                self.inner.append(event);
                Box::pin(std::future::ready(Ok(())))
            }
        }
    }
}

fn with_sink(max_workflows: u32) -> (AdvisoryGrpc, Arc<Sink>) {
    let sink = Arc::new(Sink {
        inner: AuditLog::new(),
        mode: std::sync::atomic::AtomicU8::new(OK),
    });
    let slot: AuditSlot = Arc::new(OnceLock::new());
    let _ = slot.set(Arc::clone(&sink) as Arc<dyn AuditOps + Send + Sync>);
    (
        AdvisoryGrpc::new(budget(max_workflows)).with_audit_slot(slot),
        sink,
    )
}

async fn declared(svc: &AdvisoryGrpc) -> Option<WorkflowCorrelation> {
    let resp = svc
        .declare_workflow(req(declare()))
        .await
        .expect("declare")
        .into_inner();
    let Some(declare_workflow_response::Outcome::Success(ok)) = resp.outcome else {
        panic!("declare refused: {resp:?}");
    };
    Some(WorkflowCorrelation {
        workflow_ref: ok.workflow_ref,
        ..Default::default()
    })
}

/// Review of the I-WA8 build (Medium-1): a declare dropped while its
/// record is pending (a client deadline) gives its budget slot back.
#[tokio::test]
async fn a_declare_dropped_mid_record_leaks_no_budget_slot() {
    let (svc, sink) = with_sink(1);
    sink.mode.store(HANG, std::sync::atomic::Ordering::SeqCst);
    let dropped = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        svc.declare_workflow(req(declare())),
    )
    .await;
    assert!(dropped.is_err(), "the record was expected to hang");
    assert_eq!(
        svc.active_workflows(),
        0,
        "the dropped declare kept its slot"
    );
}

/// Review of the I-WA8 build (Low-3): a refused record stops an end and a
/// phase advance from taking effect, and a refused declare frees its slot.
#[tokio::test]
async fn a_refused_record_leaves_end_and_advance_without_effect() {
    let (svc, sink) = with_sink(2);
    let correlation = declared(&svc).await;
    sink.mode.store(FAIL, std::sync::atomic::Ordering::SeqCst);
    assert!(svc
        .phase_advance(req(PhaseAdvanceRequest {
            correlation: correlation.clone(),
            next_phase_id: 9,
            next_phase_tag: "x".into(),
        }))
        .await
        .is_err());
    assert!(svc
        .end_workflow(req(EndWorkflowRequest {
            correlation: correlation.clone(),
        }))
        .await
        .is_err());
    assert!(svc.declare_workflow(req(declare())).await.is_err());
    assert_eq!(svc.active_workflows(), 1, "a refused declare kept its slot");
    let table = svc.workflow_table();
    let t = table.lock().expect("table");
    assert_eq!(t.active_count(), 1, "the refused end took effect");
    let wf = kiseki_common::advisory::WorkflowRef(
        correlation
            .and_then(|c| c.workflow_ref)
            .expect("ref")
            .handle
            .try_into()
            .expect("16 bytes"),
    );
    assert_eq!(
        t.get(&wf).expect("workflow").current_phase.0,
        1,
        "the refused advance took effect"
    );
}

/// Review of the I-WA8 build (Medium-2): under the production profile a
/// lifecycle call without an authenticated tenant is refused, not
/// recorded unattributed.
#[tokio::test]
async fn a_tenantless_call_is_refused_when_a_tenant_is_required() {
    let (svc, log) = audited(2);
    let svc = svc.with_tenant_required(true);
    let err = svc
        .declare_workflow(Request::new(declare()))
        .await
        .expect_err("declared without a tenant");
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert_eq!(svc.active_workflows(), 0);
    assert_eq!(log.total_events(), 0);
}

/// Review of the I-WA8 build (High-1): lifecycle calls past the node's
/// admission rate are refused before they are decided or recorded, so
/// they cannot exhaust the node's audit budget.
#[tokio::test]
async fn lifecycle_calls_past_the_admission_rate_are_refused_unrecorded() {
    let (svc, log) = audited(8);
    let svc = svc.with_lifecycle_rate(0, 2);
    declared(&svc).await;
    declared(&svc).await;
    let err = svc
        .declare_workflow(req(declare()))
        .await
        .expect_err("admitted past the rate");
    assert_eq!(err.code(), tonic::Code::ResourceExhausted);
    assert_eq!(advisory_records(&log).len(), 2);
    assert_eq!(svc.active_workflows(), 2);
}
