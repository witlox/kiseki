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
        .map(|e| (e.event_type, e.description))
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
