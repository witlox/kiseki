//! gRPC service implementation for Workflow Advisory.
//!
//! Wraps `WorkflowTable` and `BudgetEnforcer` behind the tonic-generated
//! `WorkflowAdvisoryService` trait. Proto types use `oneof` outcomes —
//! domain errors are returned inside the oneof, not as `tonic::Status`.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kiseki_audit::{audit_text, AuditText, Reported};
use kiseki_common::advisory::{InForce, PhaseId, WorkflowRef, WorkloadProfile};
use kiseki_proto::v1::{
    declare_workflow_response, end_workflow_response, get_workflow_status_response,
    phase_advance_response, workflow_advisory_service_server::WorkflowAdvisoryService,
    AdvisoryClientMessage, AdvisoryServerMessage, DeclareWorkflowRequest, DeclareWorkflowResponse,
    DeclareWorkflowSuccess, Empty, EndWorkflowRequest, EndWorkflowResponse,
    GetWorkflowStatusRequest, GetWorkflowStatusResponse, PhaseAdvanceRequest, PhaseAdvanceResponse,
    SubscribeTelemetryRequest, TelemetryEvent, WorkflowCorrelation,
    WorkflowStatus as ProtoWorkflowStatus,
};
use prost::Message as _;
use tonic::{Request, Response, Status};

use crate::bounds::{may_be_temp, Asks, CompositionsSlot, LOOK_MAX};
use crate::budget::BudgetConfig;
use crate::counting::{Count, Counts, Hinted};
use crate::error::AdvisoryError;
use crate::rules::RulesSlot;
use crate::served::{Channel, OwnUseSlot, Samples};
use crate::telemetry_budget_kernel::hint_payload_admissible;
use crate::tenants::{Limits, Place, Tenants};
use crate::workflow::{Life, WorkflowEntry, WorkflowTable};
use kiseki_common::ids::OrgId;
use kiseki_common::locks::LockOrWarn;
use tokio::time::Instant;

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
    use kiseki_proto::v1::AdvisoryErrorCode as Code;
    let code = match e {
        AdvisoryError::WorkflowNotFound
        | AdvisoryError::ScopeViolation
        | AdvisoryError::ScopeNotFound
        | AdvisoryError::TtlExpired
        | AdvisoryError::WorkflowUnknown => Code::ScopeNotFound,
        AdvisoryError::BudgetExceeded(_) | AdvisoryError::ChildExceedsParentCeiling(_) => {
            Code::BudgetExceeded
        }
        AdvisoryError::DeclareRateExceeded => Code::DeclareRateExceeded,
        AdvisoryError::ProfileNotAllowed(_) => Code::ProfileNotAllowed,
        AdvisoryError::PhaseNotMonotonic { .. } => Code::PhaseNotMonotonic,
        AdvisoryError::AdvisoryDisabled | AdvisoryError::Stopping => Code::AdvisoryDisabled,
        AdvisoryError::RetentionPolicyConflict => Code::RetentionPolicyConflict,
        AdvisoryError::PriorityNotAllowed => Code::PriorityNotAllowed,
        AdvisoryError::PrefetchBudgetExceeded => Code::PrefetchBudgetExceeded,
        AdvisoryError::HintTooLarge => Code::HintTooLarge,
        AdvisoryError::ForbiddenTargetField(_) => Code::ForbiddenTargetField,
        AdvisoryError::ProfileRevoked => Code::ProfileRevoked,
        AdvisoryError::PriorityRevoked => Code::PriorityRevoked,
    };
    kiseki_proto::v1::AdvisoryError {
        code: code.into(),
        message: e.to_string(),
        padding: Vec::new(),
    }
}

fn acknowledged(
    hint_id: Vec<u8>,
    outcome: kiseki_proto::v1::hint_ack::Outcome,
    error: Option<kiseki_proto::v1::AdvisoryError>,
) -> AdvisoryServerMessage {
    AdvisoryServerMessage {
        payload: Some(kiseki_proto::v1::advisory_server_message::Payload::HintAck(
            kiseki_proto::v1::HintAck {
                hint_id,
                outcome: outcome.into(),
                error,
            },
        )),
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
pub struct CallerTenant(pub OrgId);

/// Until when the caller's certificate is valid, in milliseconds since 1970. A connection can
/// outlive it, so each call and each message asks (I-WA3).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CallerUntil(pub u64);

/// Who asks.
#[derive(Clone, Copy, Debug)]
pub struct Caller {
    /// Absent without TLS.
    pub tenant: Option<OrgId>,
    /// See [`CallerUntil`].
    pub until_ms: Option<u64>,
}

impl Caller {
    fn of<T>(request: &Request<T>) -> Self {
        let of = request.extensions();
        Self {
            tenant: of.get::<CallerTenant>().map(|of| of.0),
            until_ms: of.get::<CallerUntil>().map(|until| until.0),
        }
    }

    /// Whether its certificate is valid now.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = now.map_or(u128::MAX, |now| now.as_millis());
        self.until_ms.is_none_or(|until| now <= u128::from(until))
    }

    /// How long to wait for its next message: until its certificate has ended, and [`SILENCE`] at
    /// most.
    #[must_use]
    pub(crate) fn patience(&self) -> Duration {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        // It is valid for all of its last millisecond.
        let end = |until: u64| Duration::from_millis(until.saturating_add(1));
        let left = |until| end(until).saturating_sub(now.unwrap_or_default());
        self.until_ms
            .map_or(SILENCE, |until| SILENCE.min(left(until)))
    }
}

/// How long a workflow lives if its declaration does not say, and at most (I-WA10).
const TTL: (u64, u64) = (3600, 24 * 3600);

/// How long a call that is recorded waits for the ones of its tenant before it.
const TURN: Duration = Duration::from_secs(2);

/// What a client may call its hint (`advisory.proto`, `Hint.hint_id`).
const HINT_ID_MAX: usize = 16;

/// The most that one message of a client takes: a hint with [`MAX_PREFETCH_TUPLES`], each
/// of an id as text and two numbers. More is refused before it is read.
pub const MESSAGE_MAX: usize = 512 << 10;

/// How many tuples a prefetch hint may bring. There is no setting for it.
const MAX_PREFETCH_TUPLES: u32 = 4096;

/// What of a hint is limited (I-WA16).
#[derive(Clone, Copy)]
pub(crate) enum HintSize {
    /// Of a prefetch hint.
    Tuples(usize),
    /// Of any other.
    Bytes(usize),
}

impl HintSize {
    pub(crate) fn fits(self) -> bool {
        let (is_prefetch, tuples, bytes) = match self {
            Self::Tuples(tuples) => (true, tuples, 0),
            Self::Bytes(bytes) => (false, 0, bytes),
        };
        let or_most = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        hint_payload_admissible(
            is_prefetch,
            or_most(tuples),
            MAX_PREFETCH_TUPLES,
            or_most(bytes),
        )
    }
}

/// How long a stream of hints may say nothing.
pub(crate) const SILENCE: Duration = Duration::from_secs(600);

/// How often a stream that says nothing looks whether the service is still on.
pub(crate) const LOOK: Duration = Duration::from_secs(1);

/// How long a client has to take an answer on a stream.
pub(crate) const TAKEN: Duration = Duration::from_secs(5);

fn no_such_workflow() -> Status {
    Status::not_found("workflow not found")
}

fn too_many() -> Status {
    Status::resource_exhausted("too many advisory calls; retry later")
}

fn not_recorded() -> Status {
    Status::unavailable("this cannot be recorded now, so it is not done; retry later")
}

fn stopping() -> Status {
    Status::unavailable("the node stops; go on with another one")
}

/// Runs to its end also if the client goes away meanwhile. What is on record has happened.
async fn whole<T: Send + 'static>(
    what: impl std::future::Future<Output = Result<T, Status>> + Send + 'static,
) -> Result<T, Status> {
    tokio::spawn(what).await.unwrap_or_else(|_| Err(stopping()))
}

/// ADR-021 §14 D2.
fn cannot_tell() -> Status {
    Status::unavailable("this node cannot tell now what holds for the tenant; retry later")
}

fn switched_off() -> Status {
    Status::failed_precondition(AdvisoryError::AdvisoryDisabled.to_string())
}

/// The last word of a subscription that ends because the service was switched off (I-WA18).
fn revoked() -> Status {
    Status::failed_precondition("subscription-revoked: advisory disabled")
}

fn expired() -> Status {
    Status::unauthenticated("the client's certificate has expired: connect with a new one")
}

/// gRPC handler for the Workflow Advisory service.
#[derive(Clone)]
pub struct AdvisoryGrpc {
    table: Arc<Mutex<WorkflowTable>>,
    tenants: Arc<Tenants>,
    samples: Arc<Samples>,
    compositions: CompositionsSlot,
    /// I-WA8: `None` only where no audit is wanted (unit tests). The
    /// runtime always sets it.
    audit: Option<AuditSlot>,
    /// I-WA8 under the production profile: a call with no authenticated
    /// tenant is refused rather than recorded unattributed.
    tenant_required: bool,
    /// I-WA8: where the number of hints goes. `None` only in tests.
    counts: Option<Counts>,
    /// Held from taking the counts until they are recorded.
    recording: Arc<Mutex<()>>,
    /// Whether the node stops: streams end then, or it would wait for them.
    stopping: Arc<tokio::sync::watch::Sender<bool>>,
}

/// Something about a workflow is being recorded, and takes effect then. When this is dropped, it is
/// done or has failed, and the workflow's time can end it again.
struct Holding {
    table: Arc<Mutex<WorkflowTable>>,
    of: WorkflowRef,
}

impl Drop for Holding {
    fn drop(&mut self) {
        let mut table = self.table.lock().lock_or_warn("grpc.table");
        if let Some(entry) = table.get_mut(&self.of) {
            entry.held = false;
        }
    }
}

impl AdvisoryGrpc {
    /// Create a new advisory gRPC handler with a fresh internal
    /// workflow table. Used by callers that don't need to share the
    /// table with another subsystem.
    #[must_use]
    pub fn new(budget_config: BudgetConfig) -> Self {
        let table = WorkflowTable::under(RulesSlot::fixed(budget_config));
        Self::with_table(Arc::new(Mutex::new(table)))
    }

    /// Create an advisory gRPC handler over a pre-shared workflow
    /// table. The data-path gateway has the table's [`WorkflowTable::known`],
    /// so its `x-kiseki-workflow-ref` header validation observes workflows
    /// declared via this gRPC service in real time. What holds for tenants is what holds for
    /// the table.
    #[must_use]
    pub fn with_table(table: Arc<Mutex<WorkflowTable>>) -> Self {
        let rules = table.lock().lock_or_warn("grpc.table").rules();
        Self {
            table,
            tenants: Tenants::new(Limits::default(), rules),
            samples: Arc::new(Samples::new(OwnUseSlot::default())),
            compositions: CompositionsSlot::default(),
            audit: None,
            tenant_required: false,
            counts: None,
            recording: Arc::default(),
            stopping: Arc::default(),
        }
    }

    /// Refuse calls that carry no authenticated tenant (the
    /// production profile; I-WA8 records go to the tenant's shard).
    #[must_use]
    pub fn with_tenant_required(mut self, required: bool) -> Self {
        self.tenant_required = required;
        self
    }

    /// Other limits than the defaults (tests).
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.tenants = Tenants::new(limits, self.tenants.rules().clone());
        self
    }

    /// Serve telemetry of what is in `slot`. Until it is set, subscriptions are refused.
    #[must_use]
    pub fn with_own_use(mut self, slot: OwnUseSlot) -> Self {
        self.samples = Arc::new(Samples::new(slot));
        self
    }

    /// Look up what hints name in what is in `slot`. Until it is set, a hint that has to be looked up
    /// ends its stream.
    #[must_use]
    pub fn with_compositions(mut self, slot: CompositionsSlot) -> Self {
        self.compositions = slot;
        self
    }

    /// Record every lifecycle occurrence in the audit log behind `slot`
    /// (I-WA8). Until the slot is set, lifecycle calls are refused.
    #[must_use]
    pub fn with_audit_slot(mut self, slot: AuditSlot) -> Self {
        self.audit = Some(slot);
        self
    }

    /// Record how many hints there were (I-WA8).
    #[must_use]
    pub fn with_counts(mut self, counts: Counts) -> Self {
        self.counts = Some(counts);
        self
    }

    /// Workflows currently holding a budget slot.
    #[must_use]
    pub fn active_workflows(&self) -> u32 {
        self.tenants.workflows()
    }

    /// What each tenant may ask, to share with the TCP stream.
    #[must_use]
    pub fn tenants(&self) -> Arc<Tenants> {
        Arc::clone(&self.tenants)
    }

    /// The shared workflow table.
    #[must_use]
    pub fn workflow_table(&self) -> Arc<Mutex<WorkflowTable>> {
        self.table.clone()
    }

    /// Ends all streams, now and from now on.
    pub fn stop(&self) {
        self.stopping.send_replace(true);
        self.record_hints(Tenants::close);
    }

    fn record_hints(&self, taken: impl FnOnce(&Tenants) -> Vec<Count>) {
        if let Some(counts) = &self.counts {
            // What was taken is on record before somebody else finds nothing left to record.
            let _turn = self.recording.lock().lock_or_warn("grpc.recording");
            counts.record(taken(&self.tenants));
        }
    }

    /// Resolves when the node stops.
    async fn stops(&self) {
        let mut stopping = self.stopping.subscribe();
        // It fails only if nobody can say so any more.
        let _ = stopping.wait_for(|stops| *stops).await;
    }

    /// To be called once a second: takes one sample for all subscribers, has the hints of that
    /// second recorded, and the ends of workflows whose time is over, for each tenant apart.
    pub fn tick(&self) {
        self.record_hints(Tenants::counted);
        self.samples.take(&self.tenants.subscribed());
        let (over, switched_off) = {
            let mut table = self.table.lock().lock_or_warn("grpc.table");
            (table.take_over(Instant::now()), table.take_switched_off())
        };
        self.end_all(
            over,
            "end-workflow: its time was over: workflow=",
            Tenants::may_end,
        );
        self.end_all(
            switched_off,
            "end-workflow: the service was switched off: workflow=",
            Tenants::may_end_switched_off,
        );
    }

    /// Has the end of these recorded for each tenant apart, as fast as they `may`. The rest waits for
    /// the next look.
    fn end_all(
        &self,
        over: Vec<(Option<OrgId>, WorkflowRef)>,
        why: &'static str,
        may: fn(&Tenants) -> bool,
    ) {
        let mut by_owner = std::collections::HashMap::<_, Vec<_>>::new();
        for (owner, of) in over {
            let table = Arc::clone(&self.table);
            by_owner
                .entry(owner)
                .or_default()
                .push(Holding { table, of });
        }
        for (owner, endings) in by_owner {
            let this = self.clone();
            tokio::spawn(async move {
                for ending in endings {
                    let what = audit_text![why, wf_text(&ending.of)];
                    let is_told =
                        may(&this.tenants) && this.record(owner, LIFECYCLE, what).await.is_ok();
                    if !is_told {
                        // The rest waits too, for the next look.
                        return;
                    }
                    this.is_ended(owner, &ending);
                }
            });
        }
    }

    fn is_ended(&self, owner: Option<OrgId>, ending: &Holding) {
        let mut table = self.table.lock().lock_or_warn("grpc.table");
        let was = table.end(&ending.of);
        drop(table);
        if was {
            self.tenants.is_gone(owner);
        }
    }

    /// Who asks, if it may ask at all.
    fn caller<T>(&self, request: &Request<T>) -> Result<Caller, Status> {
        let caller = Caller::of(request);
        if caller.tenant.is_none() && self.tenant_required {
            return Err(Status::permission_denied(
                "the advisory service needs an authenticated tenant (I-WA8)",
            ));
        }
        caller.is_valid().then_some(caller).ok_or_else(expired)
    }

    /// What holds for `who` now.
    fn holds(&self, who: Option<OrgId>) -> Result<InForce, Status> {
        self.tenants.rules().of(who).ok_or_else(cannot_tell)
    }

    /// Whether the service is on for `who`, at least for what is there.
    fn is_on(&self, who: Option<OrgId>) -> Result<(), Status> {
        let is_on = self.holds(who)?.state.allows_hints();
        is_on.then_some(()).ok_or_else(switched_off)
    }

    /// Resolves when it is not any more. A stream that says nothing has to end too.
    async fn is_switched_off(&self, who: Option<OrgId>) -> Status {
        loop {
            tokio::time::sleep(LOOK).await;
            if let Err(end) = self.is_on(who) {
                return end;
            }
        }
    }

    /// As [`Self::turn`], for a call about a workflow. One that `who` does not have is told so
    /// first, or a tenant whose clients ask for such ones again and again could do nothing else.
    async fn turn_for(
        &self,
        who: Option<OrgId>,
        of: &WorkflowRef,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, Status> {
        if self.find(who, of, |_| ()).is_none() {
            return Err(self.none_such(who, of).await);
        }
        self.turn(who).await
    }

    /// Admits one call that is recorded, and waits for the tenant's calls before it.
    async fn turn(&self, who: Option<OrgId>) -> Result<tokio::sync::OwnedMutexGuard<()>, Status> {
        if !self.tenants.may_record(who) {
            return Err(too_many());
        }
        let turn = self.tenants.turn(who).lock_owned();
        let turn = tokio::time::timeout(TURN, turn).await;
        turn.map_err(|_| not_recorded())
    }

    /// I-WA8, route (a): one record for this occurrence, durable before it
    /// takes effect. `Err` means the caller must not let it take effect.
    async fn record(
        &self,
        who: Option<OrgId>,
        event_type: kiseki_audit::AuditEventType,
        description: AuditText,
    ) -> Result<(), Status> {
        let Some(slot) = self.audit.as_ref() else {
            return Ok(());
        };
        let log = slot.get().ok_or_else(not_recorded)?;
        let event = advisory_event(who, event_type, description);
        log.append_committed(event).await.map_err(|error| {
            tracing::debug!(%error, "advisory audit record not durable");
            not_recorded()
        })
    }

    /// What `f` finds in the workflow, if `who` has it now.
    fn find<T>(
        &self,
        who: Option<OrgId>,
        of: &WorkflowRef,
        f: impl FnOnce(&mut WorkflowEntry) -> T,
    ) -> Option<T> {
        let mut table = self.table.lock().lock_or_warn("grpc.table");
        table.of(who, of, Instant::now()).map(f)
    }

    /// The answer about a workflow that `who` does not have, whether there is none or it is
    /// another tenant's (I-WA6): the same steps, the same record and the same words.
    async fn none_such(&self, who: Option<OrgId>, of: &WorkflowRef) -> Status {
        // There may be one, and the service was switched off since the call came.
        if let Err(off) = self.is_on(who) {
            return off;
        }
        // In this order: what is not recorded uses nothing up that others need.
        if !self.tenants.may_be_refused(who) || !self.tenants.may_record(who) {
            return too_many();
        }
        let what = audit_text![
            "scope-violation: no such workflow of this tenant: workflow=",
            wf_text(of)
        ];
        let told = self.record(who, LIFECYCLE, what).await;
        told.err().unwrap_or_else(no_such_workflow)
    }

    /// Records that `who` asked for more than it gets.
    async fn over_budget(
        &self,
        who: Option<OrgId>,
        what: &'static str,
        error: &AdvisoryError,
    ) -> Result<(), Status> {
        let what = audit_text!["budget-exceeded: ", what, " refused: ", Reported(error)];
        self.record(who, BUDGET_EXCEEDED, what).await
    }

    /// Answers one message of a stream. `Err` ends the stream.
    async fn message(
        &self,
        caller: Caller,
        bound: &WorkflowRef,
        msg: &AdvisoryClientMessage,
    ) -> Result<Option<AdvisoryServerMessage>, Status> {
        use kiseki_proto::v1::advisory_client_message::Payload;
        use kiseki_proto::v1::hint_ack;

        if !caller.is_valid() {
            return Err(expired());
        }
        self.is_on(caller.tenant)?;
        let named = extract_wf_ref(msg.correlation.as_ref()).ok();
        let is_there = named == Some(*bound) && self.find(caller.tenant, bound, |_| ()).is_some();
        if !is_there {
            let named = named.unwrap_or(WorkflowRef([0; 16]));
            return Err(self.none_such(caller.tenant, &named).await);
        }
        let (mut prefetch, mut asks) = (0, Some(Asks::Nothing));
        let (mut hint_id, size) = match msg.payload {
            // A keep-alive has no answer.
            Some(Payload::Heartbeat(_)) => return Ok(None),
            Some(Payload::Hint(ref h)) => {
                asks = Asks::of(h);
                (h.hint_id.clone(), HintSize::Bytes(h.encoded_len()))
            }
            Some(Payload::Prefetch(ref p)) => {
                let bytes = p.tuples.iter().map(|tuple| tuple.length);
                prefetch = bytes.fold(0, u64::saturating_add);
                (p.hint_id.clone(), HintSize::Tuples(p.tuples.len()))
            }
            Some(Payload::CollectiveAnnouncement(ref c)) => {
                (c.hint_id.clone(), HintSize::Bytes(c.encoded_len()))
            }
            None => {
                asks = None;
                (Vec::new(), HintSize::Bytes(0))
            }
        };
        let fits = size.fits() && hint_id.len() <= HINT_ID_MAX;
        let (who, of) = (caller.tenant, Some(*bound));
        let charged = self
            .tenants
            .charge(who, of, if fits { prefetch } else { 0 });
        let (outcome, error) = match charged {
            Err(why @ AdvisoryError::PrefetchBudgetExceeded) => (
                hint_ack::Outcome::Throttled,
                Some(domain_error_to_proto(&why)),
            ),
            Err(_) => (hint_ack::Outcome::Throttled, None),
            Ok(charged) => {
                let judged = match asks {
                    _ if !fits => Some(Err(AdvisoryError::HintTooLarge)),
                    Some(asks) => Some(self.judged(who, bound, asks).await?),
                    // Such as one that only a later version knows.
                    None => None,
                };
                let (outcome, error, hinted) = match judged {
                    Some(Ok(())) => (hint_ack::Outcome::Accepted, None, Hinted::Accepted),
                    None => (hint_ack::Outcome::Rejected, None, Hinted::Invalid),
                    // A record for each, so not more than the tenant gets of those.
                    Some(Err(_)) if !self.tenants.may_refuse_hint(who) => {
                        (hint_ack::Outcome::Throttled, None, Hinted::Throttled)
                    }
                    Some(Err(why)) => {
                        self.record_refused(who, bound, &why).await?;
                        let error = Some(domain_error_to_proto(&why));
                        (hint_ack::Outcome::Rejected, error, Hinted::Invalid)
                    }
                };
                match charged.settle(hinted) {
                    Ok(()) => (outcome, error),
                    Err(_) => (hint_ack::Outcome::Throttled, None),
                }
            }
        };
        // The client knows its hint by this. It is not sent back at any length.
        hint_id.truncate(HINT_ID_MAX);
        Ok(Some(acknowledged(hint_id, outcome, error)))
    }

    /// Whether the hint of `who` for the workflow `bound` may ask for that (I-WA14). `Err` ends the
    /// stream.
    async fn judged(
        &self,
        who: Option<OrgId>,
        bound: &WorkflowRef,
        asks: Asks,
    ) -> Result<Result<(), AdvisoryError>, Status> {
        match asks {
            Asks::Nothing => Ok(Ok(())),
            Asks::Priority(priority) => {
                let judged = self.find(who, bound, |entry| entry.hint_priority(priority));
                match judged {
                    Some(judged) => Ok(judged),
                    // Its time was over just now.
                    None => Err(self.none_such(who, bound).await),
                }
            }
            Asks::Temp(of) => {
                let cannot = "this node cannot look the composition up now; retry later";
                let cannot = || Status::unavailable(cannot);
                let all = Arc::clone(self.compositions.get().ok_or_else(cannot)?);
                let look = may_be_temp(all, self.tenants.lookups(who), who, of);
                let looked = tokio::select! {
                    () = self.stops() => return Err(stopping()),
                    looked = tokio::time::timeout(LOOK_MAX, look) => looked,
                };
                let judged = looked.map_err(|_| cannot())?.map_err(|_| cannot())?;
                // That can have taken a while.
                self.is_on(who)?;
                Ok(judged)
            }
        }
    }

    /// I-WA8: one record for a hint that asked for what it may not.
    async fn record_refused(
        &self,
        who: Option<OrgId>,
        bound: &WorkflowRef,
        why: &AdvisoryError,
    ) -> Result<(), Status> {
        if matches!(why, AdvisoryError::HintTooLarge) {
            return self.over_budget(who, "hint", why).await;
        }
        let kind = if matches!(why, AdvisoryError::ScopeNotFound) {
            "scope-violation: hint-rejected: workflow="
        } else {
            "hint-rejected: workflow="
        };
        let what = audit_text![kind, wf_text(bound), " reason=", Reported(why)];
        self.record(who, LIFECYCLE, what).await
    }

    /// Sends one event for each channel and sample, until the workflow or the certificate ends or
    /// nobody listens.
    async fn tell(self, to: Subscriber) {
        let Subscriber {
            caller,
            tenant,
            workflow,
            times_disabled,
            channels,
            mut samples,
            events,
            place,
        } = to;
        let is_revoked = || match self.holds(Some(tenant)) {
            Ok(holds) if holds.state.allows_hints() && holds.times_disabled == times_disabled => {
                None
            }
            Ok(_) => Some(revoked()),
            Err(cannot_tell) => Some(cannot_tell),
        };
        loop {
            let end = tokio::select! {
                biased;
                () = events.closed() => return,
                () = self.stops() => Some(stopping()),
                more = samples.changed() => match more {
                    Err(_) => return,
                    Ok(()) if !caller.is_valid() => Some(expired()),
                    Ok(()) => is_revoked().or_else(|| {
                        let is_there = self.find(Some(tenant), &workflow, |_| ()).is_some();
                        (!is_there).then(no_such_workflow)
                    }),
                },
            };
            if let Some(end) = end {
                let is_switched_off = end.code() == tonic::Code::FailedPrecondition;
                // Whoever does not read keeps no place.
                let _ = tokio::time::timeout(TAKEN, events.send(Err(end))).await;
                drop((events, place));
                if is_switched_off {
                    self.record_revoked(tenant, &workflow).await;
                }
                return;
            }
            let level = samples.borrow_and_update().get(&tenant).copied();
            // A client that has not taken the last events misses these.
            let Some(level) = level.filter(|_| events.capacity() >= channels.len()) else {
                continue;
            };
            for channel in &channels {
                let _ = events.try_send(Ok(channel.event(level)));
            }
        }
    }

    /// I-WA18: that the service was switched off ended a subscription. Nobody waits for this, so it
    /// is tried until it is on record.
    async fn record_revoked(&self, tenant: OrgId, workflow: &WorkflowRef) {
        loop {
            let what = audit_text!["subscription-revoked: workflow=", wf_text(workflow)];
            let is_told = self.tenants.may_end_switched_off()
                && self.record(Some(tenant), LIFECYCLE, what).await.is_ok();
            if is_told {
                return;
            }
            tokio::select! {
                () = self.stops() => return,
                () = tokio::time::sleep(LOOK) => {}
            }
        }
    }

    /// Answers the messages of a stream until it ends.
    async fn answer(
        self,
        caller: Caller,
        bound: WorkflowRef,
        mut messages: tonic::Streaming<AdvisoryClientMessage>,
        answers: tokio::sync::mpsc::Sender<Result<AdvisoryServerMessage, Status>>,
        _place: Place,
    ) {
        loop {
            let answer = tokio::select! {
                biased;
                () = self.stops() => Err(stopping()),
                () = answers.closed() => return,
                end = self.is_switched_off(caller.tenant) => Err(end),
                message = tokio::time::timeout(caller.patience(), messages.message()) => {
                    match message {
                        Ok(Ok(Some(message))) => self.message(caller, &bound, &message).await,
                        // One that is too large. If the client is gone, nobody hears it.
                        Ok(Err(refused)) => Err(refused),
                        Ok(Ok(None)) => return,
                        Err(_) if caller.is_valid() => return,
                        Err(_) => Err(expired()),
                    }
                }
            };
            let Some(answer) = answer.transpose() else {
                continue;
            };
            let is_over = answer.is_err();
            let taken = tokio::time::timeout(TAKEN, answers.send(answer)).await;
            if is_over || !matches!(taken, Ok(Ok(()))) {
                return;
            }
        }
    }
}

/// Whether the workflow may go on to `next` by what `holds` now, in the order of ADR-021 §14 D5. A
/// workflow of a tenant whose service is being switched off ends with its phase:
/// [`AdvisoryError::AdvisoryDisabled`].
fn may_advance(entry: &WorkflowEntry, next: PhaseId, holds: &InForce) -> Result<(), AdvisoryError> {
    entry.clone().advance_phase(next)?;
    if !holds.state.allows_declare() {
        return Err(AdvisoryError::AdvisoryDisabled);
    }
    let most = holds.budget.max_phases_per_workflow;
    if entry.phases() >= u64::from(most) {
        return Err(AdvisoryError::BudgetExceeded(
            "phases of the workflow".into(),
        ));
    }
    entry.may_go_on(&holds.bounds)
}

/// Whether a workflow of `profile` may begin by what `holds` now.
fn may_declare(profile: WorkloadProfile, holds: &InForce) -> Result<(), AdvisoryError> {
    if !holds.state.allows_declare() {
        return Err(AdvisoryError::AdvisoryDisabled);
    }
    if !holds.bounds.allows(profile, None) {
        return Err(AdvisoryError::ProfileNotAllowed(profile.name().into()));
    }
    Ok(())
}

fn advanced(outcome: Result<(), AdvisoryError>) -> Response<PhaseAdvanceResponse> {
    use phase_advance_response::Outcome;
    let outcome = match outcome {
        Ok(()) => Outcome::Ok(Empty {}),
        Err(e) => Outcome::Error(domain_error_to_proto(&e)),
    };
    let outcome = Some(outcome);
    Response::new(PhaseAdvanceResponse { outcome })
}

fn declared(outcome: Result<WorkflowRef, AdvisoryError>) -> Response<DeclareWorkflowResponse> {
    use declare_workflow_response::Outcome;
    let outcome = match outcome {
        Ok(of) => Outcome::Success(DeclareWorkflowSuccess {
            workflow_ref: Some(to_proto_ref(&of)),
            available_pools: Vec::new(),
        }),
        Err(e) => Outcome::Error(domain_error_to_proto(&e)),
    };
    let outcome = Some(outcome);
    Response::new(DeclareWorkflowResponse { outcome })
}

/// Somebody who gets telemetry.
struct Subscriber {
    caller: Caller,
    tenant: OrgId,
    workflow: WorkflowRef,
    /// As with [`Life::times_disabled`].
    times_disabled: [u64; 2],
    channels: Vec<Channel>,
    samples: tokio::sync::watch::Receiver<crate::served::Sample>,
    events: tokio::sync::mpsc::Sender<Result<TelemetryEvent, Status>>,
    place: Place,
}

const LIFECYCLE: kiseki_audit::AuditEventType = kiseki_audit::AuditEventType::AdvisoryWorkflow;
const BUDGET_EXCEEDED: kiseki_audit::AuditEventType =
    kiseki_audit::AuditEventType::AdvisoryBudgetExceeded;

#[allow(clippy::result_large_err)] // tonic::Status is large by design
#[tonic::async_trait]
impl WorkflowAdvisoryService for AdvisoryGrpc {
    async fn declare_workflow(
        &self,
        request: Request<DeclareWorkflowRequest>,
    ) -> Result<Response<DeclareWorkflowResponse>, Status> {
        let _s = kiseki_tracing::span("WorkflowAdvisoryService.DeclareWorkflow");
        let who = self.caller(&request)?.tenant;
        if !self.holds(who)?.state.allows_declare() {
            return Ok(declared(Err(AdvisoryError::AdvisoryDisabled)));
        }
        let request = request.into_inner();
        let profile = proto_profile_to_domain(request.profile)?;
        let phase = PhaseId(request.initial_phase_id);
        let ttl = match u64::from(request.ttl_seconds) {
            0 => TTL.0,
            ttl if ttl <= TTL.1 => ttl,
            _ => return Err(Status::invalid_argument("ttl_seconds: 86400 at most")),
        };
        // As with an advance that is refused.
        let is_refused = matches!(
            may_declare(profile, &self.holds(who)?),
            Err(AdvisoryError::ProfileNotAllowed(_))
        );
        if is_refused && !self.tenants.may_be_refused(who) {
            return Err(too_many());
        }
        let turn = self.turn(who).await?;
        // That can have taken a while: by what holds now.
        let holds = self.holds(who)?;
        match may_declare(profile, &holds) {
            Ok(()) => {}
            Err(off @ AdvisoryError::AdvisoryDisabled) => return Ok(declared(Err(off))),
            Err(why) => {
                let what = audit_text!["declare-workflow-rejected: reason=", Reported(&why)];
                self.record(who, LIFECYCLE, what).await?;
                return Ok(declared(Err(why)));
            }
        }

        // The place is free again if the record below fails.
        let place = match self.tenants.declare(who) {
            Ok(place) => place,
            Err(e) => {
                self.over_budget(who, "declare-workflow", &e).await?;
                return Ok(declared(Err(e)));
            }
        };
        let wf_ref = WorkflowRef(uuid::Uuid::new_v4().into_bytes());
        let this = self.clone();
        let is_on = whole(async move {
            let (_turn, place) = (turn, place); // In this order: the turn is given up last.
            let what = audit_text![
                "declare-workflow: workflow=",
                wf_text(&wf_ref),
                " phase=",
                phase.0
            ];
            this.record(who, LIFECYCLE, what).await?;
            // It is on record. If the service was switched off meanwhile, this ends with the others;
            // if this node cannot tell any more, its time is over at once.
            let now = this.holds(who);
            let life = Life {
                owner: who,
                since: Some(Instant::now()),
                ttl: if now.is_ok() {
                    Duration::from_secs(ttl)
                } else {
                    // Not 0, which is for ever.
                    Duration::from_millis(1)
                },
                times_disabled: holds.times_disabled,
            };
            let mut table = this.table.lock().lock_or_warn("grpc.table");
            table.declare_for(life, wf_ref, profile, phase, holds.bounds);
            place.keep();
            Ok(life.goes_on(&now?))
        })
        .await?;
        let answer = is_on.then_some(wf_ref);
        Ok(declared(answer.ok_or(AdvisoryError::AdvisoryDisabled)))
    }

    async fn end_workflow(
        &self,
        request: Request<EndWorkflowRequest>,
    ) -> Result<Response<EndWorkflowResponse>, Status> {
        let _s = kiseki_tracing::span("WorkflowAdvisoryService.EndWorkflow");
        let who = self.caller(&request)?.tenant;
        let is_off = || {
            let error = domain_error_to_proto(&AdvisoryError::AdvisoryDisabled);
            Response::new(EndWorkflowResponse {
                outcome: Some(end_workflow_response::Outcome::Error(error)),
            })
        };
        if !self.holds(who)?.state.allows_hints() {
            return Ok(is_off());
        }
        let of = extract_wf_ref(request.get_ref().correlation.as_ref())?;
        let turn = self.turn_for(who, &of).await?;
        // That can have taken a while.
        if !self.holds(who)?.state.allows_hints() {
            return Ok(is_off());
        }

        let owner = self.find(who, &of, |entry| {
            entry.held = true;
            entry.life.owner
        });
        let Some(owner) = owner else {
            return Err(self.none_such(who, &of).await);
        };
        let table = Arc::clone(&self.table);
        let ending = Holding { table, of };
        let this = self.clone();
        whole(async move {
            let (_turn, ending) = (turn, ending);
            let what = audit_text!["end-workflow: workflow=", wf_text(&of)];
            this.record(who, LIFECYCLE, what).await?;
            this.is_ended(owner, &ending);
            Ok(())
        })
        .await?;

        Ok(Response::new(EndWorkflowResponse {
            outcome: Some(end_workflow_response::Outcome::Ok(Empty {})),
        }))
    }

    async fn phase_advance(
        &self,
        request: Request<PhaseAdvanceRequest>,
    ) -> Result<Response<PhaseAdvanceResponse>, Status> {
        let _s = kiseki_tracing::span("WorkflowAdvisoryService.PhaseAdvance");
        let who = self.caller(&request)?.tenant;
        let of = extract_wf_ref(request.get_ref().correlation.as_ref())?;
        let next = PhaseId(request.get_ref().next_phase_id);
        let holds = self.holds(who)?;
        if !holds.state.allows_hints() {
            return Ok(advanced(Err(AdvisoryError::AdvisoryDisabled)));
        }
        // Whoever asks for the same again and again fills the audit log no faster than whoever
        // asks for workflows that are not there, and keeps nobody else of its tenant out.
        let is_refused = match self.find(who, &of, |entry| may_advance(entry, next, &holds)) {
            None => return Err(self.none_such(who, &of).await),
            // This is no refusal: it ends the workflow.
            Some(Err(AdvisoryError::AdvisoryDisabled)) => false,
            Some(outcome) => outcome.is_err(),
        };
        if is_refused && !self.tenants.may_be_refused(who) {
            return Err(too_many());
        }
        let turn = self.turn(who).await?;
        // That can have taken a while: by what holds now.
        let holds = self.holds(who)?;
        if !holds.state.allows_hints() {
            return Ok(advanced(Err(AdvisoryError::AdvisoryDisabled)));
        }

        // Decide again, on a copy, record the outcome, then apply it (I-WA8 route
        // (a): the record is durable before the advance takes effect).
        let decided = self.find(who, &of, |entry| {
            entry.held = true;
            (entry.life.owner, may_advance(entry, next, &holds))
        });
        let Some((owner, outcome)) = decided else {
            return Err(self.none_such(who, &of).await);
        };
        let table = Arc::clone(&self.table);
        let holding = Holding { table, of };
        let description = match &outcome {
            Ok(()) => audit_text!["phase-advance: workflow=", wf_text(&of), " phase=", next.0],
            Err(AdvisoryError::AdvisoryDisabled) => audit_text![
                "end-workflow: its phase was over, and the service is being switched off: workflow=",
                wf_text(&of)
            ],
            Err(e) => audit_text![
                "phase-advance-rejected: workflow=",
                wf_text(&of),
                " phase=",
                next.0,
                " reason=",
                Reported(e)
            ],
        };
        let this = self.clone();
        whole(async move {
            let (_turn, holding) = (turn, holding);
            let event_type = match &outcome {
                Err(AdvisoryError::BudgetExceeded(_)) => BUDGET_EXCEEDED,
                _ => LIFECYCLE,
            };
            this.record(who, event_type, description).await?;
            if outcome.is_ok() {
                // Also if its time was over meanwhile: the advance is on record.
                let mut table = holding.table.lock().lock_or_warn("grpc.table");
                let bounds = holds.bounds;
                let _ = table
                    .get_mut(&of)
                    .map(|entry| entry.begin_phase(next, bounds));
            }
            if matches!(outcome, Err(AdvisoryError::AdvisoryDisabled)) {
                this.is_ended(owner, &holding);
            }
            drop(holding);
            Ok(advanced(outcome))
        })
        .await
    }

    async fn get_workflow_status(
        &self,
        request: Request<GetWorkflowStatusRequest>,
    ) -> Result<Response<GetWorkflowStatusResponse>, Status> {
        let _s = kiseki_tracing::span("WorkflowAdvisoryService.GetWorkflowStatus");
        let who = self.caller(&request)?.tenant;
        if !self.holds(who)?.state.allows_hints() {
            let error = domain_error_to_proto(&AdvisoryError::AdvisoryDisabled);
            return Ok(Response::new(GetWorkflowStatusResponse {
                outcome: Some(get_workflow_status_response::Outcome::Error(error)),
            }));
        }
        let of = extract_wf_ref(request.get_ref().correlation.as_ref())?;
        let Some(phase) = self.find(who, &of, |entry| entry.current_phase) else {
            return Err(self.none_such(who, &of).await);
        };
        Ok(Response::new(GetWorkflowStatusResponse {
            outcome: Some(get_workflow_status_response::Outcome::Status(
                ProtoWorkflowStatus {
                    current_phase_id: phase.0,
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
        let caller = self.caller(&request)?;
        self.is_on(caller.tenant)?;
        let Some(place) = self.tenants.stream(caller.tenant) else {
            return Err(too_many());
        };
        let mut messages = request.into_inner();
        let (answers, out) = tokio::sync::mpsc::channel(64);

        // The first message binds the stream to its workflow.
        let first = tokio::select! {
            () = self.stops() => return Err(stopping()),
            first = tokio::time::timeout(TAKEN, messages.message()) => first,
        };
        let first = first
            .map_err(|_| Status::deadline_exceeded("expected initial message"))?
            .map_err(|e| Status::internal(format!("stream read error: {e}")))?
            .ok_or_else(|| Status::invalid_argument("empty stream — expected initial message"))?;
        let bound = extract_wf_ref(first.correlation.as_ref())?;
        if let Some(answer) = self.message(caller, &bound, &first).await? {
            let _ = answers.try_send(Ok(answer));
        }
        let this = self.clone();
        tokio::spawn(this.answer(caller, bound, messages, answers, place));

        let out_stream = tokio_stream::wrappers::ReceiverStream::new(out);
        Ok(Response::new(Box::pin(out_stream)))
    }

    type SubscribeTelemetryStream =
        Pin<Box<dyn tokio_stream::Stream<Item = Result<TelemetryEvent, Status>> + Send>>;

    async fn subscribe_telemetry(
        &self,
        request: Request<SubscribeTelemetryRequest>,
    ) -> Result<Response<Self::SubscribeTelemetryStream>, Status> {
        let _s = kiseki_tracing::span("WorkflowAdvisoryService.SubscribeTelemetry");
        let caller = self.caller(&request)?;
        let request = request.into_inner();
        let workflow = extract_wf_ref(request.correlation.as_ref())?;
        let channels = Channel::asked(request.subscription.as_ref())?;
        let tenant = caller.tenant.ok_or_else(|| {
            Status::failed_precondition("telemetry is about a tenant: use its certificate")
        })?;
        if !self.samples.is_ready() {
            return Err(Status::unavailable("the node is starting; retry later"));
        }
        let who = Some(tenant);
        self.is_on(who)?;
        let turn = self.turn_for(who, &workflow).await?;
        // That can have taken a while.
        self.is_on(who)?;
        let times_disabled = self.holds(who)?.times_disabled;
        if self.find(who, &workflow, |_| ()).is_none() {
            return Err(self.none_such(who, &workflow).await);
        }
        let Some(place) = self.tenants.subscribe(who) else {
            let error = AdvisoryError::BudgetExceeded("telemetry subscriptions".into());
            self.over_budget(who, "telemetry-subscribed", &error)
                .await?;
            return Err(Status::resource_exhausted(error.to_string()));
        };
        let (events, out) = tokio::sync::mpsc::channel(2 * channels.len());
        let this = self.clone();
        whole(async move {
            let (_turn, place) = (turn, place);
            let what = audit_text!["telemetry-subscribed: workflow=", wf_text(&workflow)];
            this.record(who, LIFECYCLE, what).await?;
            let samples = this.samples.listen();
            tokio::spawn(this.tell(Subscriber {
                caller,
                tenant,
                workflow,
                times_disabled,
                channels,
                samples,
                events,
                place,
            }));
            Ok(())
        })
        .await?;
        let out = tokio_stream::wrappers::ReceiverStream::new(out);
        Ok(Response::new(Box::pin(out)))
    }
}

#[cfg(test)]
mod tests {
    use super::{domain_error_to_proto, AdvisoryError as E};
    use kiseki_proto::v1::AdvisoryErrorCode as Code;

    /// By name, as `advisory.proto` has them. The numbers were wrong for most of them.
    #[test]
    fn an_error_has_its_own_code() {
        let of = String::new;
        let phase = E::PhaseNotMonotonic {
            current: 2,
            requested: 1,
        };
        for (error, code) in [
            (E::AdvisoryDisabled, Code::AdvisoryDisabled),
            (E::ProfileNotAllowed(of()), Code::ProfileNotAllowed),
            (E::PriorityNotAllowed, Code::PriorityNotAllowed),
            (E::BudgetExceeded(of()), Code::BudgetExceeded),
            (E::ChildExceedsParentCeiling(of()), Code::BudgetExceeded),
            (E::DeclareRateExceeded, Code::DeclareRateExceeded),
            (E::HintTooLarge, Code::HintTooLarge),
            (E::ForbiddenTargetField(of()), Code::ForbiddenTargetField),
            (phase, Code::PhaseNotMonotonic),
            (E::ProfileRevoked, Code::ProfileRevoked),
            (E::PriorityRevoked, Code::PriorityRevoked),
            (E::RetentionPolicyConflict, Code::RetentionPolicyConflict),
            (E::WorkflowUnknown, Code::ScopeNotFound),
            (E::TtlExpired, Code::ScopeNotFound),
            (E::PrefetchBudgetExceeded, Code::PrefetchBudgetExceeded),
        ] {
            assert_eq!(domain_error_to_proto(&error).code(), code, "{error}");
        }
    }
}
