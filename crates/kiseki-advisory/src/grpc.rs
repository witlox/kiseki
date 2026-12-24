//! gRPC service implementation for Workflow Advisory.
//!
//! Wraps `WorkflowTable` and `BudgetEnforcer` behind the tonic-generated
//! `WorkflowAdvisoryService` trait. Proto types use `oneof` outcomes —
//! domain errors are returned inside the oneof, not as `tonic::Status`.

use std::pin::Pin;
use std::sync::{Arc, Mutex};

use kiseki_audit::{audit_text, AuditText, Reported};
use kiseki_common::advisory::{PhaseId, WorkflowRef, WorkloadProfile};
use kiseki_proto::v1::{
    declare_workflow_response, end_workflow_response, get_workflow_status_response,
    phase_advance_response, workflow_advisory_service_server::WorkflowAdvisoryService,
    AdvisoryClientMessage, AdvisoryServerMessage, DeclareWorkflowRequest, DeclareWorkflowResponse,
    DeclareWorkflowSuccess, Empty, EndWorkflowRequest, EndWorkflowResponse,
    GetWorkflowStatusRequest, GetWorkflowStatusResponse, PhaseAdvanceRequest, PhaseAdvanceResponse,
    SubscribeTelemetryRequest, TelemetryEvent, WorkflowCorrelation,
    WorkflowStatus as ProtoWorkflowStatus,
};
use tonic::{Request, Response, Status};

use crate::budget::{BudgetConfig, BudgetEnforcer};
use crate::error::AdvisoryError;
use crate::workflow::WorkflowTable;
use kiseki_common::locks::LockOrWarn;

// ============================================================================
// Conversion helpers
// ============================================================================

#[allow(clippy::result_large_err)] // tonic::Status is large by design
fn extract_wf_ref(corr: Option<&WorkflowCorrelation>) -> Result<WorkflowRef, Status> {
    let c = corr.ok_or_else(|| Status::invalid_argument("correlation required"))?;
    let proto_ref = c
        .workflow_ref
        .as_ref()
        .ok_or_else(|| Status::invalid_argument("workflow_ref required"))?;
    if proto_ref.handle.len() != 16 {
        return Err(Status::invalid_argument(
            "workflow_ref handle must be 16 bytes",
        ));
    }
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&proto_ref.handle);
    Ok(WorkflowRef(bytes))
}

fn to_proto_ref(wf: &WorkflowRef) -> kiseki_proto::v1::WorkflowRef {
    kiseki_proto::v1::WorkflowRef {
        handle: wf.0.to_vec(),
    }
}

fn domain_error_to_proto(e: &AdvisoryError) -> kiseki_proto::v1::AdvisoryError {
    let code = match e {
        AdvisoryError::WorkflowNotFound
        | AdvisoryError::ScopeViolation
        | AdvisoryError::ScopeNotFound
        | AdvisoryError::WorkflowUnknown => 14, // ScopeNotFound / NOT_FOUND
        AdvisoryError::BudgetExceeded(_) => 5, // BudgetExceeded
        AdvisoryError::ProfileNotAllowed(_) => 3, // ProfileNotAllowed
        AdvisoryError::PhaseNotMonotonic { .. } => 9, // PhaseNotMonotonic
        AdvisoryError::AdvisoryDisabled => 2,  // AdvisoryDisabled
        AdvisoryError::ChildExceedsParentCeiling(_) => 6,
        AdvisoryError::RetentionPolicyConflict => 10,
        AdvisoryError::PriorityNotAllowed => 11,
        AdvisoryError::PrefetchBudgetExceeded => 12,
        AdvisoryError::ForbiddenTargetField(_) => 13,
        AdvisoryError::ProfileRevoked => 15,
        AdvisoryError::PriorityRevoked => 16,
        AdvisoryError::TtlExpired => 17,
    };
    kiseki_proto::v1::AdvisoryError {
        code,
        message: e.to_string(),
        padding: Vec::new(),
    }
}

#[allow(clippy::result_large_err)]
fn proto_profile_to_domain(val: i32) -> Result<WorkloadProfile, Status> {
    match val {
        1 => Ok(WorkloadProfile::AiTraining),
        2 => Ok(WorkloadProfile::AiInference),
        3 => Ok(WorkloadProfile::HpcCheckpoint),
        4 => Ok(WorkloadProfile::BatchEtl),
        5 => Ok(WorkloadProfile::Interactive),
        _ => Err(Status::invalid_argument("unknown workload profile")),
    }
}

fn advisory_event(
    tenant: Option<kiseki_common::ids::OrgId>,
    event_type: kiseki_audit::AuditEventType,
    description: AuditText,
) -> kiseki_audit::AuditEvent {
    use kiseki_common::ids::{NodeId, SequenceNumber};
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
    kiseki_audit::AuditEvent {
        sequence: SequenceNumber(0),
        timestamp: DeltaTimestamp {
            hlc: HybridLogicalClock {
                physical_ms: 0,
                logical: 0,
                node_id: NodeId(0),
            },
            wall: WallTime {
                millis_since_epoch: 0,
                timezone: "UTC".into(),
            },
            quality: ClockQuality::Ntp,
        },
        event_type,
        tenant_id: tenant,
        actor: tenant.map_or_else(
            || "advisory:unauthenticated".into(),
            |t| audit_text!["tenant:", t],
        ),
        description,
        origin_node: None,
    }
}

/// A workflow's id in a record: 32 hex digits.
fn wf_text(r: &WorkflowRef) -> AuditText {
    audit_text![uuid::Uuid::from_bytes(r.0).simple()]
}

// ============================================================================
// Service implementation
// ============================================================================

/// The audit log the advisory service records lifecycle events in, set
/// once by the runtime when its audit log exists. The advisory runtime
/// starts first, so it holds the slot rather than the log.
pub type AuditSlot = Arc<std::sync::OnceLock<Arc<dyn kiseki_audit::AuditOps + Send + Sync>>>;

/// The tenant the caller's workload certificate speaks for, put in the
/// request extensions by the server's interceptor. A client cannot set
/// request extensions. Absent without TLS (the development profile).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CallerTenant(pub kiseki_common::ids::OrgId);

/// gRPC handler for the Workflow Advisory service.
pub struct AdvisoryGrpc {
    table: Arc<Mutex<WorkflowTable>>,
    budget: Arc<Mutex<BudgetEnforcer>>,
    /// I-WA8: `None` only where no audit is wanted (unit tests). The
    /// runtime always sets it.
    audit: Option<AuditSlot>,
    /// I-WA8 under the production profile: a lifecycle call with no
    /// authenticated tenant is refused rather than recorded unattributed.
    tenant_required: bool,
    /// Serializes lifecycle calls (decide, record, apply) and admits them
    /// at a bounded rate, so advisory records cannot crowd the data path's
    /// audit commits out of the node's audit budget (ADR-021; review of
    /// the I-WA8 build, High-1 and Low-1).
    lifecycle: tokio::sync::Mutex<LifecycleAdmission>,
}

/// Token bucket for advisory lifecycle calls on one node.
#[derive(Debug)]
struct LifecycleAdmission {
    per_sec: u32,
    burst: u32,
    tokens: f64,
    last: std::time::Instant,
}

impl LifecycleAdmission {
    fn new(per_sec: u32, burst: u32) -> Self {
        Self {
            per_sec,
            burst,
            tokens: f64::from(burst),
            last: std::time::Instant::now(),
        }
    }

    fn admit(&mut self) -> bool {
        let now = std::time::Instant::now();
        let refill = now.duration_since(self.last).as_secs_f64() * f64::from(self.per_sec);
        self.tokens = (self.tokens + refill).min(f64::from(self.burst));
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Default lifecycle admission: 50 calls a second, bursts of 100. A
/// twentieth of the node's D32b audit rate (1000/s), so advisory records
/// alone cannot exhaust it (architect default, 2026-12-21).
pub const LIFECYCLE_PER_SEC: u32 = 50;
/// See [`LIFECYCLE_PER_SEC`].
pub const LIFECYCLE_BURST: u32 = 100;

/// Releases a reserved workflow-budget slot unless the declare committed
/// it, so a declare dropped mid-record (a client deadline) leaks no slot
/// (review of the I-WA8 build, Medium-1).
struct ReservedSlot {
    budget: Arc<Mutex<BudgetEnforcer>>,
    armed: bool,
}

impl Drop for ReservedSlot {
    fn drop(&mut self) {
        if self.armed {
            self.budget
                .lock()
                .lock_or_warn("grpc.budget")
                .release_workflow();
        }
    }
}

impl AdvisoryGrpc {
    /// Create a new advisory gRPC handler with a fresh internal
    /// workflow table. Used by callers that don't need to share the
    /// table with another subsystem.
    #[must_use]
    pub fn new(budget_config: BudgetConfig) -> Self {
        Self::with_table(Arc::new(Mutex::new(WorkflowTable::new())), budget_config)
    }

    /// Create an advisory gRPC handler over a pre-shared workflow
    /// table. The data-path gateway holds the same `Arc` so its
    /// `x-kiseki-workflow-ref` header validation observes workflows
    /// declared via this gRPC service in real time (no out-of-band
    /// sync, no eventual consistency window).
    #[must_use]
    pub fn with_table(table: Arc<Mutex<WorkflowTable>>, budget_config: BudgetConfig) -> Self {
        Self {
            table,
            budget: Arc::new(Mutex::new(BudgetEnforcer::new(budget_config))),
            audit: None,
            tenant_required: false,
            lifecycle: tokio::sync::Mutex::new(LifecycleAdmission::new(
                LIFECYCLE_PER_SEC,
                LIFECYCLE_BURST,
            )),
        }
    }

    /// Refuse lifecycle calls that carry no authenticated tenant (the
    /// production profile; I-WA8 records go to the tenant's shard).
    #[must_use]
    pub fn with_tenant_required(mut self, required: bool) -> Self {
        self.tenant_required = required;
        self
    }

    /// Override the lifecycle admission rate (tests; operators keep the
    /// default).
    #[must_use]
    pub fn with_lifecycle_rate(mut self, per_sec: u32, burst: u32) -> Self {
        self.lifecycle = tokio::sync::Mutex::new(LifecycleAdmission::new(per_sec, burst));
        self
    }

    /// Workflows currently holding a budget slot.
    #[must_use]
    pub fn active_workflows(&self) -> u32 {
        self.budget
            .lock()
            .lock_or_warn("grpc.budget")
            .active_workflows()
    }

    /// Take the lifecycle lock and admit one call, or refuse it before it
    /// is decided or recorded.
    async fn admit_lifecycle(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, LifecycleAdmission>, Status> {
        let mut gate = self.lifecycle.lock().await;
        if gate.admit() {
            Ok(gate)
        } else {
            Err(Status::resource_exhausted(
                "advisory lifecycle rate exceeded; retry later",
            ))
        }
    }

    /// Record every lifecycle occurrence in the audit log behind `slot`
    /// (I-WA8). Until the slot is set, lifecycle calls are refused.
    #[must_use]
    pub fn with_audit_slot(mut self, slot: AuditSlot) -> Self {
        self.audit = Some(slot);
        self
    }

    /// I-WA8, route (a): one record for this occurrence, durable before it
    /// takes effect. `Err` means the caller must not let it take effect.
    async fn record<T>(
        &self,
        req: &Request<T>,
        event_type: kiseki_audit::AuditEventType,
        description: AuditText,
    ) -> Result<(), Status> {
        let Some(slot) = self.audit.as_ref() else {
            return Ok(());
        };
        let Some(log) = slot.get() else {
            return Err(Status::unavailable(
                "audit log not ready: advisory lifecycle refused (I-WA8)",
            ));
        };
        let tenant = req.extensions().get::<CallerTenant>().map(|t| t.0);
        if tenant.is_none() && self.tenant_required {
            return Err(Status::permission_denied(
                "advisory lifecycle needs an authenticated tenant (I-WA8)",
            ));
        }
        log.append_committed(advisory_event(tenant, event_type, description))
            .await
            .map_err(|e| Status::unavailable(format!("advisory audit record not durable: {e}")))
    }

    /// Borrow the shared workflow table — used by the runtime to wire
    /// the same `Arc` into the gateway's S3 path.
    #[must_use]
    pub fn workflow_table(&self) -> Arc<Mutex<WorkflowTable>> {
        self.table.clone()
    }
}

impl AdvisoryGrpc {
    /// Process a single client message: check budget, extract `hint_id`, send ack.
    async fn process_client_message(
        msg: &AdvisoryClientMessage,
        budget: &Arc<Mutex<BudgetEnforcer>>,
        tx: &tokio::sync::mpsc::Sender<Result<AdvisoryServerMessage, Status>>,
    ) {
        use kiseki_proto::v1::advisory_client_message::Payload;
        use kiseki_proto::v1::advisory_server_message::Payload as ServerPayload;
        use kiseki_proto::v1::hint_ack;

        // Extract hint_id for the ack (from Hint or PrefetchHint payloads).
        let hint_id = match msg.payload {
            Some(Payload::Hint(ref h)) => h.hint_id.clone(),
            Some(Payload::Prefetch(ref p)) => p.hint_id.clone(),
            Some(Payload::Heartbeat(_)) => {
                // Heartbeat: no ack needed, just keep-alive.
                tracing::trace!("advisory stream: heartbeat received");
                return;
            }
            Some(Payload::CollectiveAnnouncement(ref c)) => c.hint_id.clone(),
            None => Vec::new(),
        };

        // Budget check.
        let outcome = {
            let mut b = budget.lock().lock_or_warn("grpc.budget");
            match b.try_hint() {
                Ok(()) => {
                    tracing::debug!("advisory hint accepted");
                    hint_ack::Outcome::Accepted
                }
                Err(ref e) => {
                    tracing::debug!(error = %e, "advisory hint throttled");
                    hint_ack::Outcome::Throttled
                }
            }
        };

        // Send HintAck back (best-effort).
        let ack = AdvisoryServerMessage {
            payload: Some(ServerPayload::HintAck(kiseki_proto::v1::HintAck {
                hint_id,
                outcome: outcome.into(),
                error: None,
            })),
            padding: Vec::new(),
        };
        let _ = tx.send(Ok(ack)).await;
    }
}

#[allow(clippy::result_large_err)] // tonic::Status is large by design
#[tonic::async_trait]
impl WorkflowAdvisoryService for AdvisoryGrpc {
    async fn declare_workflow(
        &self,
        request: Request<DeclareWorkflowRequest>,
    ) -> Result<Response<DeclareWorkflowResponse>, Status> {
        let _s = kiseki_tracing::span("WorkflowAdvisoryService.DeclareWorkflow");
        let profile = proto_profile_to_domain(request.get_ref().profile)?;
        let phase = PhaseId(request.get_ref().initial_phase_id);
        let _lifecycle = self.admit_lifecycle().await?;

        // Budget check. The slot is reserved here and released if the
        // record below fails.
        let refused = self
            .budget
            .lock()
            .lock_or_warn("grpc.budget")
            .try_declare()
            .err();
        if let Some(e) = refused {
            self.record(
                &request,
                kiseki_audit::AuditEventType::AdvisoryBudgetExceeded,
                audit_text!["budget-exceeded: declare-workflow refused: ", Reported(&e)],
            )
            .await?;
            return Ok(Response::new(DeclareWorkflowResponse {
                outcome: Some(declare_workflow_response::Outcome::Error(
                    domain_error_to_proto(&e),
                )),
            }));
        }

        // Generate workflow ref via UUID.
        let handle = uuid::Uuid::new_v4().into_bytes();
        let wf_ref = WorkflowRef(handle);

        let mut slot = ReservedSlot {
            budget: Arc::clone(&self.budget),
            armed: true,
        };
        self.record(
            &request,
            kiseki_audit::AuditEventType::AdvisoryWorkflow,
            audit_text![
                "declare-workflow: workflow=",
                wf_text(&wf_ref),
                " phase=",
                phase.0
            ],
        )
        .await?;

        let mut table = self.table.lock().lock_or_warn("grpc.table");
        table.declare(wf_ref, profile, phase);
        slot.armed = false;

        Ok(Response::new(DeclareWorkflowResponse {
            outcome: Some(declare_workflow_response::Outcome::Success(
                DeclareWorkflowSuccess {
                    workflow_ref: Some(to_proto_ref(&wf_ref)),
                    available_pools: Vec::new(),
                },
            )),
        }))
    }

    async fn end_workflow(
        &self,
        request: Request<EndWorkflowRequest>,
    ) -> Result<Response<EndWorkflowResponse>, Status> {
        let _s = kiseki_tracing::span("WorkflowAdvisoryService.EndWorkflow");
        let wf_ref = extract_wf_ref(request.get_ref().correlation.as_ref())?;
        let _lifecycle = self.admit_lifecycle().await?;

        let exists = self
            .table
            .lock()
            .lock_or_warn("grpc.table")
            .get(&wf_ref)
            .is_some();
        if exists {
            self.record(
                &request,
                kiseki_audit::AuditEventType::AdvisoryWorkflow,
                audit_text!["end-workflow: workflow=", wf_text(&wf_ref)],
            )
            .await?;
        }

        let mut table = self.table.lock().lock_or_warn("grpc.table");
        let ended = table.end(&wf_ref);

        if ended {
            let mut budget = self.budget.lock().lock_or_warn("grpc.budget");
            budget.release_workflow();
        }

        Ok(Response::new(EndWorkflowResponse {
            outcome: Some(end_workflow_response::Outcome::Ok(Empty {})),
        }))
    }

    async fn phase_advance(
        &self,
        request: Request<PhaseAdvanceRequest>,
    ) -> Result<Response<PhaseAdvanceResponse>, Status> {
        let _s = kiseki_tracing::span("WorkflowAdvisoryService.PhaseAdvance");
        let wf_ref = extract_wf_ref(request.get_ref().correlation.as_ref())?;
        let next = PhaseId(request.get_ref().next_phase_id);
        let _lifecycle = self.admit_lifecycle().await?;

        // Decide on a copy, record the outcome, then apply it (I-WA8 route
        // (a): the record is durable before the advance takes effect).
        let outcome = {
            let table = self.table.lock().lock_or_warn("grpc.table");
            let mut probe = table
                .get(&wf_ref)
                .cloned()
                .ok_or_else(|| Status::not_found("workflow not found"))?;
            probe.advance_phase(next)
        };
        let description = match &outcome {
            Ok(()) => audit_text![
                "phase-advance: workflow=",
                wf_text(&wf_ref),
                " phase=",
                next.0
            ],
            Err(e) => audit_text![
                "phase-advance-rejected: workflow=",
                wf_text(&wf_ref),
                " phase=",
                next.0,
                " reason=",
                Reported(e)
            ],
        };
        self.record(
            &request,
            kiseki_audit::AuditEventType::AdvisoryWorkflow,
            description,
        )
        .await?;

        let mut table = self.table.lock().lock_or_warn("grpc.table");
        let entry = table
            .get_mut(&wf_ref)
            .ok_or_else(|| Status::not_found("workflow not found"))?;

        if let Err(e) = outcome.and_then(|()| entry.advance_phase(next)) {
            return Ok(Response::new(PhaseAdvanceResponse {
                outcome: Some(phase_advance_response::Outcome::Error(
                    domain_error_to_proto(&e),
                )),
            }));
        }

        Ok(Response::new(PhaseAdvanceResponse {
            outcome: Some(phase_advance_response::Outcome::Ok(Empty {})),
        }))
    }

    async fn get_workflow_status(
        &self,
        request: Request<GetWorkflowStatusRequest>,
    ) -> Result<Response<GetWorkflowStatusResponse>, Status> {
        let _s = kiseki_tracing::span("WorkflowAdvisoryService.GetWorkflowStatus");
        let req = request.into_inner();
        let wf_ref = extract_wf_ref(req.correlation.as_ref())?;

        let table = self.table.lock().lock_or_warn("grpc.table");
        let entry = table
            .get(&wf_ref)
            .ok_or_else(|| Status::not_found("workflow not found"))?;

        Ok(Response::new(GetWorkflowStatusResponse {
            outcome: Some(get_workflow_status_response::Outcome::Status(
                ProtoWorkflowStatus {
                    current_phase_id: entry.current_phase.0,
                    current_phase_tag: String::new(), // tag not tracked in domain yet
                    hints_accepted_last_min: 0,
                    hints_rejected_last_min: 0,
                    padding: Vec::new(),
                },
            )),
        }))
    }

    type AdvisoryStreamStream =
        Pin<Box<dyn tokio_stream::Stream<Item = Result<AdvisoryServerMessage, Status>> + Send>>;

    async fn advisory_stream(
        &self,
        request: Request<tonic::Streaming<AdvisoryClientMessage>>,
    ) -> Result<Response<Self::AdvisoryStreamStream>, Status> {
        let _s = kiseki_tracing::span("WorkflowAdvisoryService.AdvisoryStream");
        let mut in_stream = request.into_inner();
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<AdvisoryServerMessage, Status>>(64);

        // Validate first message to bind the stream to a workflow.
        // Subsequent messages must carry the same workflow_ref.
        let first_msg = in_stream
            .message()
            .await
            .map_err(|e| Status::internal(format!("stream read error: {e}")))?
            .ok_or_else(|| Status::invalid_argument("empty stream — expected initial message"))?;

        let bound_wf_ref = extract_wf_ref(
            first_msg
                .correlation
                .as_ref()
                .map(|c| c as &WorkflowCorrelation),
        )?;

        // Verify the workflow exists.
        {
            let tbl = self.table.lock().lock_or_warn("grpc.table");
            if tbl.get(&bound_wf_ref).is_none() {
                return Err(Status::not_found("workflow not found"));
            }
        }

        // Process the first message's hint.
        let budget = Arc::clone(&self.budget);
        Self::process_client_message(&first_msg, &budget, &tx).await;

        // Spawn a task to process subsequent incoming hints.
        tokio::spawn(async move {
            while let Ok(Some(msg)) = in_stream.message().await {
                // Verify correlation matches the bound workflow (defense-in-depth, I-WA3).
                if let Ok(msg_ref) =
                    extract_wf_ref(msg.correlation.as_ref().map(|c| c as &WorkflowCorrelation))
                {
                    if msg_ref.0 != bound_wf_ref.0 {
                        tracing::debug!("advisory stream: correlation mismatch, ignoring message");
                        let _ = tx
                            .send(Ok(AdvisoryServerMessage {
                                payload: Some(
                                    kiseki_proto::v1::advisory_server_message::Payload::Warning(
                                        kiseki_proto::v1::StreamWarning { kind: 0 },
                                    ),
                                ),
                                padding: Vec::new(),
                            }))
                            .await;
                        continue;
                    }
                }

                Self::process_client_message(&msg, &budget, &tx).await;
            }
            tracing::debug!("advisory stream closed by client");
        });

        let out_stream = tokio_stream::wrappers::ReceiverStream::new(rx);
        Ok(Response::new(Box::pin(out_stream)))
    }

    type SubscribeTelemetryStream =
        Pin<Box<dyn tokio_stream::Stream<Item = Result<TelemetryEvent, Status>> + Send>>;

    async fn subscribe_telemetry(
        &self,
        _request: Request<SubscribeTelemetryRequest>,
    ) -> Result<Response<Self::SubscribeTelemetryStream>, Status> {
        Err(Status::unimplemented("telemetry not yet implemented"))
    }
}
