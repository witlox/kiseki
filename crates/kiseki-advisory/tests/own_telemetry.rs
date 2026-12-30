//! I-WA5 (ADR-021 §12): the telemetry of a tenant says what the tenant itself uses and nothing
//! about others, and nobody is told that another tenant has a workflow.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use kiseki_advisory::budget::BudgetConfig;
use kiseki_advisory::grpc::{AdvisoryGrpc, AuditSlot, CallerTenant, CallerUntil};
use kiseki_advisory::rules::{Rules, RulesSlot};
use kiseki_advisory::served::{Level, OwnUse, OwnUseSlot};
use kiseki_advisory::tenants::{Limits, Rate};
use kiseki_advisory::WorkflowTable;
use kiseki_audit::{AuditEvent, AuditEventType, AuditLog, AuditOps, AuditQuery};
use kiseki_common::advisory::{InForce, OptOut, WorkflowRef};
use kiseki_common::ids::{OrgId, SequenceNumber};
use kiseki_proto::v1::telemetry_event::Body;
use kiseki_proto::v1::workflow_advisory_service_server::WorkflowAdvisoryService;
use kiseki_proto::v1::{
    declare_workflow_response, phase_advance_response, telemetry_subscription_op::Action,
    BackpressureSeverity, DeclareWorkflowRequest, EndWorkflowRequest, GetWorkflowStatusRequest,
    HeadroomBucket, PhaseAdvanceRequest, RetryAfterBucket, SubscribeTelemetryRequest,
    TelemetryChannel, TelemetryEvent, TelemetrySubscriptionOp, WorkflowCorrelation,
};
use prost::Message;
use tokio_stream::StreamExt;
use tonic::{Code, Request, Status};

const HERE: OrgId = OrgId(uuid::Uuid::from_u128(0xA11CE));
const OTHER: OrgId = OrgId(uuid::Uuid::from_u128(0xB0B));
const SHARE: u64 = 1000;

/// What each tenant holds, as a test says.
#[derive(Default)]
struct Memory(Mutex<HashMap<OrgId, u64>>);

impl Memory {
    fn holds(&self, who: OrgId, bytes: u64) {
        self.0.lock().expect("memory").insert(who, bytes);
    }
}

impl OwnUse for Memory {
    fn held_by(&self, tenants: &[OrgId]) -> Vec<u64> {
        let held = self.0.lock().expect("memory");
        let of = |who: &OrgId| held.get(who).copied().unwrap_or(0);
        tenants.iter().map(of).collect()
    }
    fn share(&self) -> u64 {
        SHARE
    }
}

/// An audit log that takes nothing while it is away.
#[derive(Default)]
struct Log {
    kept: AuditLog,
    is_away: std::sync::atomic::AtomicBool,
    /// Whose records take until it is somebody else's, or nobody's.
    slow_for: Mutex<Option<OrgId>>,
    /// What it did not take.
    refused: Mutex<Vec<String>>,
}

impl AuditOps for Log {
    fn append(&self, event: AuditEvent) {
        self.kept.append(event);
    }
    fn query(&self, q: &AuditQuery) -> Vec<AuditEvent> {
        self.kept.query(q)
    }
    fn tip(&self, of: Option<OrgId>) -> SequenceNumber {
        self.kept.tip(of)
    }
    fn total_events(&self) -> usize {
        self.kept.total_events()
    }
    fn tenant_export(&self, of: OrgId) -> Vec<AuditEvent> {
        self.kept.tenant_export(of)
    }
    fn append_committed<'a>(
        &'a self,
        event: AuditEvent,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), kiseki_audit::AuditError>> + Send + 'a>,
    > {
        Box::pin(async move {
            // So that others get their turn meanwhile, as they do in a server.
            tokio::task::yield_now().await;
            while event.tenant_id.is_some()
                && *self.slow_for.lock().expect("slow") == event.tenant_id
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if self.is_away.load(std::sync::atomic::Ordering::SeqCst) {
                let mut refused = self.refused.lock().expect("refused");
                refused.push(event.description.to_string());
                return Err(kiseki_audit::AuditError::Unavailable);
            }
            self.kept.append(event);
            Ok(())
        })
    }
}

struct There {
    svc: AdvisoryGrpc,
    memory: Arc<Memory>,
    log: Arc<Log>,
}

fn budget() -> BudgetConfig {
    BudgetConfig {
        hints_per_sec: 100,
        max_concurrent_workflows: 10,
        max_phases_per_workflow: 50,
        ..BudgetConfig::default()
    }
}

fn limits() -> Limits {
    Limits::default()
}

type Events = std::pin::Pin<
    Box<dyn tokio_stream::Stream<Item = Result<TelemetryEvent, Status>> + Send + 'static>,
>;

impl There {
    fn new(limits: Limits) -> Self {
        Self::under(RulesSlot::fixed(budget()), limits)
    }

    fn under(rules: RulesSlot, limits: Limits) -> Self {
        let (memory, log) = (Arc::new(Memory::default()), Arc::new(Log::default()));
        let audit: AuditSlot = Arc::new(OnceLock::new());
        let _ = audit.set(Arc::clone(&log) as _);
        let own_use = OwnUseSlot::default();
        let _ = own_use.set(Arc::clone(&memory) as _);
        let svc = AdvisoryGrpc::with_table(Arc::new(Mutex::new(WorkflowTable::under(rules))))
            .with_limits(limits)
            .with_audit_slot(audit)
            .with_own_use(own_use);
        Self { svc, memory, log }
    }

    async fn try_declare(&self, who: OrgId, ttl: u32) -> Result<WorkflowRef, String> {
        let asked = DeclareWorkflowRequest {
            client_id: None,
            profile: 1,
            initial_phase_id: 1,
            initial_phase_tag: String::new(),
            ttl_seconds: ttl,
        };
        let answer = self.svc.declare_workflow(by(who, asked)).await;
        match answer.map_err(|e| e.to_string())?.into_inner().outcome {
            Some(declare_workflow_response::Outcome::Success(made)) => {
                let handle = made.workflow_ref.expect("a reference").handle;
                Ok(WorkflowRef(handle.try_into().expect("16 bytes")))
            }
            other => Err(format!("{other:?}")),
        }
    }

    async fn declare(&self, who: OrgId) -> WorkflowRef {
        self.try_declare(who, 0).await.expect("declared")
    }

    async fn subscribe(&self, who: OrgId, of: WorkflowRef) -> Result<Events, Status> {
        let channels = [
            TelemetryChannel::Backpressure,
            TelemetryChannel::QosHeadroom,
        ];
        let asked = by(who, asked(of, &channels));
        Ok(self.svc.subscribe_telemetry(asked).await?.into_inner())
    }

    async fn status(&self, who: OrgId, of: WorkflowRef) -> Result<u64, Status> {
        let correlation = Some(named(of));
        let asked = by(who, GetWorkflowStatusRequest { correlation });
        self.svc.get_workflow_status(asked).await.map(|_| 1)
    }

    async fn end(&self, who: OrgId, of: WorkflowRef) -> Result<(), Status> {
        let correlation = Some(named(of));
        let asked = by(who, EndWorkflowRequest { correlation });
        self.svc.end_workflow(asked).await.map(|_| ())
    }

    /// As [`Self::end`], with the answer.
    async fn end_says(&self, who: OrgId, of: WorkflowRef) -> Result<String, Status> {
        let correlation = Some(named(of));
        let asked = by(who, EndWorkflowRequest { correlation });
        let answer = self.svc.end_workflow(asked).await?.into_inner();
        Ok(format!("{:?}", answer.outcome))
    }

    async fn advance(&self, who: OrgId, of: WorkflowRef, to: u64) -> Result<bool, Status> {
        let asked = PhaseAdvanceRequest {
            correlation: Some(named(of)),
            next_phase_id: to,
            next_phase_tag: String::new(),
        };
        let answer = self.svc.phase_advance(by(who, asked)).await?.into_inner();
        Ok(matches!(
            answer.outcome,
            Some(phase_advance_response::Outcome::Ok(_))
        ))
    }

    /// The records of a tenant, without the ids of workflows.
    fn records(&self, who: OrgId) -> Vec<(AuditEventType, String)> {
        let without_id = |text: String| match text.split_once("workflow=") {
            Some((before, after)) => format!("{before}{}", &after[32..]),
            None => text,
        };
        let records = self.log.tenant_export(who).into_iter();
        records
            .map(|e| (e.event_type, without_id(e.description.into_string())))
            .collect()
    }

    fn is_slow_for(&self, who: Option<OrgId>) {
        *self.log.slow_for.lock().expect("slow") = who;
    }

    /// How many records of a tenant begin like this.
    fn on_record(&self, who: OrgId, begins: &str) -> usize {
        let records = self.records(who).into_iter();
        records.filter(|(_, text)| text.starts_with(begins)).count()
    }

    fn is_away(&self, is_away: bool) {
        let of = &self.log.is_away;
        of.store(is_away, std::sync::atomic::Ordering::SeqCst);
    }
}

fn named(of: WorkflowRef) -> WorkflowCorrelation {
    WorkflowCorrelation {
        workflow_ref: Some(kiseki_proto::v1::WorkflowRef {
            handle: of.0.to_vec(),
        }),
        ..Default::default()
    }
}

fn by<T>(who: OrgId, asked: T) -> Request<T> {
    let mut request = Request::new(asked);
    request.extensions_mut().insert(CallerTenant(who));
    request
}

fn asked(of: WorkflowRef, channels: &[TelemetryChannel]) -> SubscribeTelemetryRequest {
    SubscribeTelemetryRequest {
        correlation: Some(named(of)),
        subscription: Some(TelemetrySubscriptionOp {
            action: Action::Add.into(),
            channels: channels.iter().map(|channel| (*channel).into()).collect(),
        }),
    }
}

/// The next `n` events, in bytes.
async fn bytes(events: &mut Events, n: usize) -> Vec<Vec<u8>> {
    let mut seen = Vec::new();
    for _ in 0..n {
        let next = tokio::time::timeout(Duration::from_secs(5), events.next()).await;
        let event = next.expect("in time").expect("an event").expect("no end");
        seen.push(event.encode_to_vec());
    }
    seen
}

async fn end_of(events: &mut Events) -> Code {
    loop {
        let next = tokio::time::timeout(Duration::from_secs(5), events.next()).await;
        match next.expect("in time").expect("an answer") {
            Ok(_) => {}
            Err(end) => return end.code(),
        }
    }
}

#[tokio::test]
async fn what_a_neighbour_uses_changes_nothing_that_a_tenant_is_told() {
    let there = There::new(limits());
    let mine = there.declare(HERE).await;
    let theirs = there.declare(OTHER).await;
    let mut events = there.subscribe(HERE, mine).await.expect("subscribed");
    let mut neighbours = there.subscribe(OTHER, theirs).await.expect("subscribed");

    there.memory.holds(HERE, 600);
    there.svc.tick();
    let alone = bytes(&mut events, 2).await;
    let unused = bytes(&mut neighbours, 2).await;
    for used in [500, 760, 1000, 1_000_000] {
        there.memory.holds(OTHER, used);
        there.svc.tick();
        assert_eq!(bytes(&mut events, 2).await, alone, "the other uses {used}");
        assert_ne!(bytes(&mut neighbours, 2).await, unused);
    }
    // And its own use does change it, or the test above would say nothing.
    there.memory.holds(HERE, 1000);
    there.svc.tick();
    assert_ne!(bytes(&mut events, 2).await, alone);
}

#[tokio::test]
async fn each_step_of_the_own_use_is_told_in_events_of_one_size() {
    use BackpressureSeverity as Severity;
    let there = There::new(limits());
    let mine = there.declare(HERE).await;
    let mut events = there.subscribe(HERE, mine).await.expect("subscribed");
    let (short, middle, long) = (
        RetryAfterBucket::Lt50ms,
        RetryAfterBucket::RetryAfterBucket2501000ms,
        RetryAfterBucket::RetryAfterBucket110s,
    );
    for (held, severity, retry, headroom) in [
        (0, Severity::Ok, short, HeadroomBucket::Ample),
        (499, Severity::Ok, short, HeadroomBucket::Ample),
        (500, Severity::Ok, short, HeadroomBucket::Moderate),
        (749, Severity::Ok, short, HeadroomBucket::Moderate),
        (750, Severity::Soft, middle, HeadroomBucket::Tight),
        (949, Severity::Soft, middle, HeadroomBucket::Tight),
        (950, Severity::Hard, long, HeadroomBucket::Exhausted),
        (2000, Severity::Hard, long, HeadroomBucket::Exhausted),
    ] {
        there.memory.holds(HERE, held);
        there.svc.tick();
        let told = bytes(&mut events, 2).await;
        assert!(told.iter().all(|event| event.len() == 128), "{told:?}");
        let decoded = |of: &Vec<u8>| TelemetryEvent::decode(&of[..]).expect("an event").body;
        let Some(Body::Backpressure(signal)) = decoded(&told[0]) else {
            panic!("{told:?}");
        };
        assert_eq!(signal.pool, None);
        assert_eq!(signal.severity(), severity, "{held}");
        assert_eq!(signal.retry_after(), retry, "{held}");
        let Some(Body::QosHeadroom(left)) = decoded(&told[1]) else {
            panic!("{told:?}");
        };
        assert_eq!(left.headroom(), headroom, "{held}");
    }
    assert_eq!(Level::of(u64::MAX, u64::MAX), Level::Exhausted);
    assert_eq!(Level::of(u64::MAX / 2, u64::MAX), Level::Ample);
}

/// All that is said about a workflow of another tenant is what is said about none: the answers of
/// all calls, the records, and what is left of the limits.
#[tokio::test]
async fn another_tenants_workflow_is_told_as_none() {
    async fn seen(there: &There, of: WorkflowRef) -> Vec<String> {
        let mut seen = Vec::new();
        let mut told = |of: Result<(), Status>| {
            let status = of.expect_err("done with a workflow that it does not have");
            seen.push(format!("{:?} {}", status.code(), status.message()));
        };
        told(there.status(HERE, of).await.map(|_| ()));
        told(there.end(HERE, of).await);
        told(there.advance(HERE, of, 2).await.map(|_| ()));
        told(there.subscribe(HERE, of).await.map(|_| ()));
        // Until its limit is used up.
        for _ in 0..8 {
            told(there.end(HERE, of).await);
        }
        seen
    }
    let none = There::new(limits());
    none.declare(OTHER).await;
    let foreign = There::new(limits());
    let theirs = foreign.declare(OTHER).await;

    let of_none = seen(&none, WorkflowRef([7; 16])).await;
    let of_theirs = seen(&foreign, theirs).await;
    assert_eq!(of_theirs, of_none);
    assert_eq!(of_none[0], "NotFound workflow not found");
    assert!(of_none
        .last()
        .is_some_and(|last| last.starts_with("ResourceExhausted")));
    assert_eq!(foreign.records(HERE), none.records(HERE));
    assert_eq!(
        none.records(HERE).len(),
        10,
        "one for each that was refused"
    );
    assert_eq!(
        foreign.records(OTHER).len(),
        1,
        "its owner hears of nothing"
    );
    assert_eq!(
        foreign.status(OTHER, theirs).await.ok(),
        Some(1),
        "it goes on"
    );
}

/// The same while nothing can be recorded.
#[tokio::test]
async fn while_the_audit_log_is_away_another_tenants_workflow_is_told_as_none() {
    let there = There::new(limits());
    let theirs = there.declare(OTHER).await;
    there.is_away(true);
    let mut answers = Vec::new();
    for of in [theirs, WorkflowRef([7; 16])] {
        let status = there.end(HERE, of).await.expect_err("ended");
        answers.push((status.code(), status.message().to_owned()));
        let status = there.subscribe(HERE, of).await.map(|_| ());
        let status = status.expect_err("subscribed");
        answers.push((status.code(), status.message().to_owned()));
    }
    assert_eq!(answers[0].0, Code::Unavailable);
    assert!(answers.iter().all(|answer| *answer == answers[0]));
}

#[tokio::test]
async fn a_tenant_uses_up_its_own_limits_only() {
    let there = There::new(limits());
    let theirs = there.declare(OTHER).await;
    let mut refused = None;
    for _ in 0..30 {
        refused = there.try_declare(HERE, 0).await.err().or(refused);
    }
    assert!(refused.is_some());
    for _ in 0..200 {
        let _ = there.svc.tenants().hint(Some(HERE), None, Ok(()), 0);
    }
    assert!(there
        .svc
        .tenants()
        .hint(Some(HERE), None, Ok(()), 0)
        .is_err());
    assert!(there
        .svc
        .tenants()
        .hint(Some(OTHER), None, Ok(()), 0)
        .is_ok());
    assert!(there.advance(OTHER, theirs, 2).await.expect("advanced"));
    there.declare(OTHER).await;
    assert!(there.records(HERE).len() <= 20, "no more than its burst");
}

/// The audit records of a node share one rate, which the data path needs too.
#[tokio::test]
async fn all_tenants_together_have_a_limit_for_what_is_recorded() {
    let mut few = limits();
    few.recorded_of_all = Rate {
        per_sec: 0,
        burst: 3,
    };
    let there = There::new(few);
    for who in 1..=3 {
        there.declare(OrgId(uuid::Uuid::from_u128(who))).await;
    }
    let refused = there.try_declare(HERE, 0).await.expect_err("declared");
    assert!(refused.contains("too many advisory calls"), "{refused}");
    assert_eq!(there.records(HERE), []);
}

/// Whoever still holds references from before a restart shuts nobody of its tenant out.
#[tokio::test(start_paused = true)]
async fn what_a_tenant_has_stays_usable_after_many_calls_about_what_it_has_not() {
    let none = WorkflowRef([7; 16]);
    let there = There::new(limits());
    let mine = there.declare(HERE).await;
    for _ in 0..40 {
        let _ = there.status(HERE, none).await;
        let _ = there.end(HERE, none).await;
        let _ = there.advance(HERE, none, 2).await;
        let _ = there.subscribe(HERE, none).await;
    }
    let last = there.end(HERE, none).await.expect_err("ended");
    assert_eq!(last.code(), Code::ResourceExhausted);
    assert_eq!(there.on_record(HERE, "scope-violation"), 10);
    assert_eq!(there.status(HERE, mine).await.ok(), Some(1));
    assert!(there.advance(HERE, mine, 2).await.expect("advanced"));
    // An advance that is refused is of the same kind.
    let again = there.advance(HERE, mine, 2).await.expect_err("told");
    assert_eq!(again.code(), Code::ResourceExhausted);
    there.end(HERE, mine).await.expect("ended");
    there.declare(HERE).await;
}

/// A client that repeats an advance of a workflow of its own does not shut its tenant out.
#[tokio::test(start_paused = true)]
async fn refused_advances_leave_room_for_other_calls() {
    let there = There::new(limits());
    let mine = there.declare(HERE).await;
    for second in 0..30 {
        for _ in 0..12 {
            assert!(!there.advance(HERE, mine, 1).await.unwrap_or(false));
        }
        let more = there.declare(HERE).await;
        let ended = there.end(HERE, more).await;
        ended.unwrap_or_else(|e| panic!("in second {second}: {e}"));
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    // Ten at once, and one a second.
    let refused = there.on_record(HERE, "phase-advance-rejected");
    assert!((35..=41).contains(&refused), "{refused}");
}

/// Whoever is let in for as many calls as the node takes does not keep ended workflows alive.
#[tokio::test(start_paused = true)]
async fn calls_do_not_hold_up_the_ends_of_workflows() {
    let there = There::new(limits());
    for _ in 0..10 {
        there.try_declare(HERE, 60).await.expect("declared");
    }
    let busy = there.svc.tenants();
    let mut left = Vec::new();
    for _ in 0..70 {
        let calls = (1..=40).flat_map(|tenant| [OrgId(uuid::Uuid::from_u128(tenant)); 10]);
        let let_in = calls
            .filter(|tenant| busy.may_record(Some(*tenant)))
            .count();
        assert!(let_in >= 200, "the node was not busy: {let_in}");
        there.svc.tick();
        tokio::time::sleep(Duration::from_secs(1)).await;
        left.push(there.svc.active_workflows());
    }
    assert_eq!(left[50], 10);
    assert_eq!(left[65], 0, "{left:?}");
}

/// What is on record has happened, whether or not the client waits for the answer.
#[tokio::test]
async fn a_client_that_goes_away_leaves_no_record_of_what_did_not_happen() {
    let there = There::new(limits());
    let mine = there.declare(HERE).await;
    there.is_slow_for(Some(HERE));
    let soon = Duration::from_millis(50);
    let ended = tokio::time::timeout(soon, there.end(HERE, mine)).await;
    assert!(ended.is_err(), "it was to go away before");
    there.is_slow_for(None);
    let gone = async {
        while there.on_record(HERE, "end-workflow") == 0 || there.svc.active_workflows() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let gone = tokio::time::timeout(Duration::from_secs(5), gone).await;
    gone.expect("on record, and not ended");

    there.is_slow_for(Some(HERE));
    let declared = tokio::time::timeout(soon, there.try_declare(HERE, 0)).await;
    assert!(declared.is_err(), "it was to go away before");
    there.is_slow_for(None);
    // Waits for the one before.
    there.declare(HERE).await;
    assert_eq!(there.on_record(HERE, "declare-workflow"), 3);
    let table = there.svc.workflow_table();
    assert_eq!(table.lock().expect("table").active_count(), 2);
    assert_eq!(there.svc.active_workflows(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_slow_record_of_one_tenant_holds_up_that_tenant_only() {
    let there = There::new(limits());
    there.declare(OTHER).await;
    there.is_slow_for(Some(HERE));
    let (slow, next, others) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(9), there.try_declare(HERE, 0)),
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let began = tokio::time::Instant::now();
            let next = there.try_declare(HERE, 0).await;
            (next, began.elapsed())
        },
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let began = tokio::time::Instant::now();
            there.declare(OTHER).await;
            began.elapsed()
        },
    );
    assert!(slow.is_err());
    assert!(next.0.expect_err("declared").contains("cannot be recorded"));
    assert_eq!(next.1.as_secs(), 2, "{:?}", next.1);
    assert!(others < Duration::from_millis(100), "{others:?}");
}

/// What a workflow's time does while something about it is being recorded.
#[tokio::test(start_paused = true)]
async fn an_advance_on_record_took_effect_also_at_the_very_end() {
    let there = There::new(limits());
    let mine = there.try_declare(HERE, 60).await.expect("declared");
    tokio::time::sleep(Duration::from_secs(59)).await;
    there.is_slow_for(Some(HERE));
    let (advanced, ()) = tokio::join!(there.advance(HERE, mine, 2), async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        there.svc.tick();
        tokio::time::sleep(Duration::from_millis(500)).await;
        there.is_slow_for(None);
    });
    assert!(advanced.expect("advanced"));
    assert_eq!(there.on_record(HERE, "phase-advance"), 1);
    assert_eq!(there.on_record(HERE, "end-workflow"), 0);
    {
        let table = there.svc.workflow_table();
        let table = table.lock().expect("table");
        assert_eq!(table.get(&mine).expect("there").current_phase.0, 2);
    }
    there.svc.tick();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(there.svc.active_workflows(), 0);
    assert_eq!(there.on_record(HERE, "end-workflow"), 1);
}

#[tokio::test(start_paused = true)]
async fn an_end_that_failed_does_not_keep_a_workflow_from_ending_at_its_time() {
    let there = There::new(limits());
    let mine = there.try_declare(HERE, 60).await.expect("declared");
    there.is_away(true);
    there.end(HERE, mine).await.expect_err("ended");
    there.is_away(false);
    tokio::time::sleep(Duration::from_secs(61)).await;
    there.svc.tick();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(there.svc.active_workflows(), 0);
}

/// Nobody asks for the end of a workflow whose time is over, so it waits for those who ask.
#[tokio::test(start_paused = true)]
async fn many_ends_at_a_time_leave_room_for_calls() {
    let there = There::new(limits());
    for tenant in 1..=60 {
        for _ in 0..10 {
            let who = OrgId(uuid::Uuid::from_u128(tenant));
            there.try_declare(who, 600).await.expect("declared");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    tokio::time::sleep(Duration::from_secs(600)).await;
    let mut ticks = 0;
    while there.svc.active_workflows() > 0 {
        ticks += 1;
        assert!(ticks < 60, "{} left", there.svc.active_workflows());
        there.svc.tick();
        tokio::time::sleep(Duration::from_millis(1)).await;
        let mine = there.declare(HERE).await;
        there.end(HERE, mine).await.expect("ended");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(ticks > 1);
}

/// Whoever does not read its events keeps no place beyond the end.
#[tokio::test(start_paused = true)]
async fn a_subscription_that_nobody_reads_ends_too() {
    let there = There::new(limits());
    let short = there.try_declare(HERE, 60).await.expect("declared");
    let long = there.declare(HERE).await;
    let mut unread = Vec::new();
    for _ in 0..4 {
        unread.push(there.subscribe(HERE, short).await.expect("subscribed"));
    }
    for _ in 0..70 {
        there.svc.tick();
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let next = there.subscribe(HERE, long).await;
    assert!(next.is_ok(), "their places are free");
    // Only what fits was kept for it.
    let mut kept = 0;
    while let Some(Ok(_)) = unread[0].next().await {
        kept += 1;
    }
    assert_eq!(kept, 4);
}

#[tokio::test(start_paused = true)]
async fn a_workflow_ends_at_its_time_and_then_gives_its_place_back() {
    let there = There::new(limits());
    let short = there.try_declare(HERE, 60).await.expect("declared");
    let long = there.try_declare(HERE, 0).await.expect("declared");
    let mut events = there.subscribe(HERE, short).await.expect("subscribed");
    let known = there.svc.workflow_table().lock().expect("table").known();
    assert!(known.is_of(Some(HERE), &short));
    assert!(
        !known.is_of(Some(OTHER), &short),
        "the data path goes by the owner"
    );

    there.is_away(true);
    tokio::time::sleep(Duration::from_secs(61)).await;
    let gone = there.status(HERE, short).await.expect_err("is there");
    assert_eq!(
        gone.code(),
        Code::Unavailable,
        "{gone:?}: it is told as none"
    );
    assert!(!known.is_of(Some(HERE), &short));
    there.svc.tick();
    assert_eq!(end_of(&mut events).await, Code::NotFound);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(there.svc.active_workflows(), 2, "its end is not on record");

    there.is_away(false);
    there.svc.tick();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(there.svc.active_workflows(), 1);
    let ends = there.records(HERE).into_iter();
    let ends = ends.filter(|(_, text)| text.starts_with("end-workflow"));
    assert_eq!(ends.count(), 1);
    assert!(there.status(HERE, long).await.is_ok());

    tokio::time::sleep(Duration::from_secs(3600)).await;
    let gone = there.status(HERE, long).await.expect_err("is there");
    assert_eq!(gone.code(), Code::NotFound, "an hour if it says nothing");
    let refused = there.try_declare(HERE, 86_401).await.expect_err("declared");
    assert!(refused.contains("86400"), "{refused}");
}

#[tokio::test(start_paused = true)]
async fn hints_are_counted_by_the_second() {
    let there = There::new(limits());
    let tenants = there.svc.tenants();
    for _ in 0..2 {
        assert!((0..100).all(|_| tenants.hint(Some(HERE), None, Ok(()), 0).is_ok()));
        assert!(tenants.hint(Some(HERE), None, Ok(()), 0).is_err());
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    tokio::time::sleep(Duration::from_secs(60)).await;
    let third = OrgId(uuid::Uuid::from_u128(3));
    assert!(tenants.hint(Some(third), None, Ok(()), 0).is_ok());
    assert_eq!(tenants.remembered(), 2, "its hints are not on record yet");
    let counts: u64 = tenants.counted().iter().map(|c| c.number).sum();
    assert_eq!(counts, 203);
    assert!(tenants.hint(Some(OTHER), None, Ok(()), 0).is_ok());
    assert_eq!(tenants.remembered(), 2, "who uses nothing is forgotten");
}

#[tokio::test]
async fn a_tenant_has_four_subscriptions_at_a_time() {
    let there = There::new(limits());
    let mine = there.declare(HERE).await;
    let mut open = Vec::new();
    for _ in 0..4 {
        open.push(there.subscribe(HERE, mine).await.expect("subscribed"));
    }
    for one_more in 5..=8 {
        let refused = there.subscribe(HERE, mine).await.map(|_| ());
        let refused = refused.expect_err("subscribed").code();
        assert_eq!(refused, Code::ResourceExhausted, "number {one_more}");
    }
    let kinds = there.records(HERE).into_iter().map(|(kind, _)| kind);
    let exceeded = kinds.filter(|kind| *kind == AuditEventType::AdvisoryBudgetExceeded);
    assert_eq!(exceeded.count(), 4);
    open.pop();
    let again = async {
        while there.subscribe(HERE, mine).await.is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let again = tokio::time::timeout(Duration::from_secs(5), again).await;
    again.expect("the place of one that is closed is free");
    let subscribed = there.records(HERE).into_iter();
    let subscribed = subscribed.filter(|(_, text)| text.starts_with("telemetry-subscribed"));
    assert_eq!(subscribed.count(), 5);
}

#[tokio::test]
async fn a_certificate_that_has_run_out_ends_calls_and_subscriptions() {
    let there = There::new(limits());
    let mine = there.declare(HERE).await;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let now = u64::try_from(now.expect("after 1970").as_millis()).expect("fits");

    let mut asked = by(HERE, asked(mine, &[TelemetryChannel::Backpressure]));
    asked.extensions_mut().insert(CallerUntil(now + 400));
    let events = there.svc.subscribe_telemetry(asked).await;
    let mut events = events.expect("subscribed").into_inner();
    there.svc.tick();
    assert_eq!(bytes(&mut events, 1).await.len(), 1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    there.svc.tick();
    assert_eq!(end_of(&mut events).await, Code::Unauthenticated);

    let correlation = Some(named(mine));
    let mut asked = by(HERE, GetWorkflowStatusRequest { correlation });
    asked.extensions_mut().insert(CallerUntil(now));
    let refused = there.svc.get_workflow_status(asked).await;
    assert_eq!(refused.expect_err("told").code(), Code::Unauthenticated);
}

#[tokio::test]
async fn a_subscription_names_the_channels_that_are_served() {
    let there = There::new(limits());
    let mine = there.declare(HERE).await;
    let ask = |channels: &[TelemetryChannel]| {
        let asked = by(HERE, asked(mine, channels));
        async { there.svc.subscribe_telemetry(asked).await.map(|_| ()) }
    };
    let twice = [TelemetryChannel::QosHeadroom; 2];
    assert!(ask(&twice).await.is_ok());
    let with_one_more = [TelemetryChannel::QosHeadroom, TelemetryChannel::OwnHotspot];
    let refused = ask(&with_one_more).await.expect_err("subscribed");
    assert_eq!(refused.code(), Code::Unimplemented);
    let refused = ask(&[]).await.expect_err("subscribed");
    assert_eq!(refused.code(), Code::InvalidArgument);

    // Without TLS there is no tenant whose use it could be.
    let request = Request::new(asked(mine, &twice));
    let refused = there.svc.subscribe_telemetry(request).await.map(|_| ());
    assert_eq!(refused.expect_err("told").code(), Code::FailedPrecondition);
}

/// What holds for [`HERE`], and changes when the test says so; nobody can tell if it is `None`.
/// For others nothing changes.
struct Holds(Mutex<Option<InForce>>);

impl Rules for Holds {
    fn of(&self, tenant: Option<OrgId>) -> Option<InForce> {
        if tenant == Some(HERE) {
            *self.0.lock().expect("holds")
        } else {
            Some(InForce::default())
        }
    }
}

impl Holds {
    fn with() -> (Arc<Self>, There) {
        let holds = Arc::new(Self(Mutex::new(Some(InForce::default()))));
        let slot = RulesSlot::default();
        slot.set(Arc::clone(&holds) as _);
        (holds, There::under(slot, limits()))
    }

    fn change(&self, f: impl FnOnce(&mut InForce)) {
        f(self.0.lock().expect("holds").as_mut().expect("known"));
    }
}

impl There {
    /// What the data path says of a workflow.
    fn is_known(&self, who: OrgId, of: WorkflowRef) -> bool {
        let known = self.svc.workflow_table().lock().expect("table").known();
        known.is_of(Some(who), &of)
    }

    /// Looks once a second until `n` workflows are left.
    async fn ends(&self, n: u32) {
        let left = async {
            while self.svc.active_workflows() != n {
                self.svc.tick();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let left = tokio::time::timeout(Duration::from_secs(5), left).await;
        left.expect("they end");
    }
}

const DISABLED: &str = "Some(Error(AdvisoryError { code: AdvisoryDisabled, message: \"advisory disabled\", padding: [] }))";

/// I-WA12 `disabled`: nothing is served from that moment on, whether the end is on record or
/// not, and the other tenant hears nothing of it.
#[tokio::test]
async fn what_is_switched_off_is_served_no_more_and_its_end_is_recorded() {
    let (holds, there) = Holds::with();
    let (mine, theirs) = (there.declare(HERE).await, there.declare(OTHER).await);
    let mut events = there.subscribe(HERE, mine).await.expect("subscribed");
    let mut others = there.subscribe(OTHER, theirs).await.expect("subscribed");
    assert!(there.is_known(HERE, mine));
    let before = there.records(HERE).len();
    there
        .log
        .is_away
        .store(true, std::sync::atomic::Ordering::SeqCst);

    holds.change(|now| {
        now.state = OptOut::Disabled;
        now.times_disabled[1] = 1;
    });
    assert!(!there.is_known(HERE, mine), "the data path");
    assert_eq!(there.try_declare(HERE, 0).await, Err(DISABLED.into()));
    assert_eq!(there.advance(HERE, mine, 2).await.ok(), Some(false));
    assert_eq!(there.end_says(HERE, mine).await.expect("told"), DISABLED);
    let refused = there.subscribe(HERE, mine).await.err().expect("refused");
    assert_eq!(refused.code(), Code::FailedPrecondition);
    there.svc.tick();
    assert_eq!(end_of(&mut events).await, Code::FailedPrecondition);
    assert_eq!(there.records(HERE).len(), before, "the audit log is away");
    assert_eq!(there.svc.active_workflows(), 2, "its end is not on record");
    let is_refused = async {
        let is_it = |text: &String| text.starts_with("subscription-revoked: ");
        while !there.log.refused.lock().expect("refused").iter().any(is_it) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let is_refused = tokio::time::timeout(Duration::from_secs(5), is_refused).await;
    is_refused.expect("tried once");

    there
        .log
        .is_away
        .store(false, std::sync::atomic::Ordering::SeqCst);
    there.ends(1).await;
    let revoked = async {
        while there.records(HERE).len() < before + 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let revoked = tokio::time::timeout(Duration::from_secs(5), revoked).await;
    revoked.expect("the subscription's end is recorded");
    let mut why: Vec<_> = there.records(HERE).split_off(before);
    why.sort_by(|a, b| a.1.cmp(&b.1));
    let why: Vec<_> = why.iter().map(|(_, text)| text.as_str()).collect();
    let expected = [
        "end-workflow: the service was switched off: ",
        "subscription-revoked: ",
    ];
    assert_eq!(why, expected);
    assert!(there.is_known(OTHER, theirs));
    assert!(there.advance(OTHER, theirs, 2).await.expect("goes on"));
    there.svc.tick();
    bytes(&mut others, 2).await;
}

/// Off and on again before this node looked: a workflow from before is over all the same, and a
/// subscription too.
#[tokio::test]
async fn a_workflow_does_not_outlive_a_switch_that_nobody_saw() {
    for level in [0, 1] {
        let (holds, there) = Holds::with();
        let mine = there.declare(HERE).await;
        let mut events = there.subscribe(HERE, mine).await.expect("subscribed");
        holds.change(|now| now.times_disabled[level] += 1);
        assert!(!there.is_known(HERE, mine));
        let refused = there.advance(HERE, mine, 2).await.expect_err("over");
        assert_eq!(refused.code(), Code::NotFound);
        there.svc.tick();
        assert_eq!(end_of(&mut events).await, Code::FailedPrecondition);
        let new = there.declare(HERE).await;
        there.ends(1).await;
        assert!(there.is_known(HERE, new), "one from after it goes on");
        assert!(there.advance(HERE, new, 2).await.expect("goes on"));
    }
}

/// A declaration waits for its record. If the service is switched off meanwhile, also if it is on
/// again by then, nobody gets the workflow, and it does not stay.
#[tokio::test]
async fn a_declaration_under_way_is_switched_off_too() {
    for state in [OptOut::Disabled, OptOut::Enabled] {
        let (holds, there) = Holds::with();
        *there.log.slow_for.lock().expect("slow") = Some(HERE);
        let switch = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            holds.change(|now| {
                now.state = state;
                now.times_disabled[0] = 1;
            });
            *there.log.slow_for.lock().expect("slow") = None;
        };
        let (made, ()) = tokio::join!(there.try_declare(HERE, 0), switch);
        assert_eq!(made, Err(DISABLED.into()));
        there.ends(0).await;
        let all = there.records(HERE);
        assert_eq!(all.len(), 2, "declared, and ended: {all:?}");
    }
}

/// If the node cannot tell any more by then, that is what it says, and what nobody can name does not
/// stay either.
#[tokio::test]
async fn a_declaration_under_way_ends_if_the_node_cannot_tell_any_more() {
    let (holds, there) = Holds::with();
    there.is_slow_for(Some(HERE));
    let lost = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let known = holds.0.lock().expect("holds").take();
        there.is_slow_for(None);
        known
    };
    let (made, known) = tokio::join!(there.try_declare(HERE, 0), lost);
    let refused = made.expect_err("declared");
    assert!(refused.contains("cannot tell"), "{refused}");
    *holds.0.lock().expect("holds") = known;
    there.ends(0).await;
}

/// ADR-021 §14 D3: a call that waited for the tenant's calls before it is judged by what holds when
/// its turn comes. That the service went off meanwhile is no violation, and none is recorded.
#[tokio::test]
async fn a_call_that_waited_is_judged_by_what_holds_then() {
    for state in [Some(OptOut::Draining), Some(OptOut::Disabled), None] {
        for asks in ["advance", "end", "subscribe"] {
            let (holds, there) = Holds::with();
            let (first, mine) = (there.declare(HERE).await, there.declare(HERE).await);
            there.is_slow_for(Some(HERE));
            let switch = async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if let Some(state) = state {
                    holds.change(|now| {
                        now.state = state;
                        now.times_disabled[1] = u64::from(state == OptOut::Disabled);
                    });
                } else {
                    *holds.0.lock().expect("holds") = None;
                }
                there.is_slow_for(None);
            };
            let call = async {
                // After the one that it has to wait for.
                tokio::time::sleep(Duration::from_millis(30)).await;
                match asks {
                    "advance" => there.advance(HERE, mine, 2).await.map(|is| is.to_string()),
                    "end" => there.end_says(HERE, mine).await,
                    _ => there.subscribe(HERE, mine).await.map(|_| "open".to_owned()),
                }
            };
            let (_, (), said) = tokio::join!(there.advance(HERE, first, 2), switch, call);
            let said = said.map_err(|e| e.code());
            let wanted = match (state, asks) {
                (None, _) => Err(Code::Unavailable),
                (Some(_), "advance") => Ok("false".to_owned()),
                (Some(OptOut::Disabled), "end") => Ok(DISABLED.to_owned()),
                (Some(OptOut::Disabled), _) => Err(Code::FailedPrecondition),
                (_, "end") => Ok("Some(Ok(Empty))".to_owned()),
                _ => Ok("open".to_owned()),
            };
            assert_eq!(said, wanted, "{state:?} {asks}");
            assert_eq!(
                there.on_record(HERE, "scope-violation"),
                0,
                "{state:?} {asks}"
            );
            let ended = there.on_record(HERE, "end-workflow: its phase was over");
            let is_ended = (state, asks) == (Some(OptOut::Draining), "advance");
            assert_eq!(ended, usize::from(is_ended), "{state:?} {asks}");
        }
    }
}

/// Many ends at once because of a switch do not hold up those of workflows whose time is over, and
/// the other way round.
#[tokio::test]
async fn ends_by_time_and_by_a_switch_have_a_limit_each() {
    let none = Rate {
        per_sec: 0,
        burst: 0,
    };
    for by_time in [true, false] {
        let holds = Arc::new(Holds(Mutex::new(Some(InForce::default()))));
        let slot = RulesSlot::default();
        slot.set(Arc::clone(&holds) as _);
        let mut limits = limits();
        if by_time {
            limits.switched_off_of_all = none;
        } else {
            limits.ends_of_all = none;
        }
        let there = There::under(slot, limits);
        let ttl = u32::from(by_time);
        there.try_declare(HERE, ttl).await.expect("declared");
        if by_time {
            tokio::time::sleep(Duration::from_millis(1100)).await;
        } else {
            holds.change(|now| now.state = OptOut::Disabled);
        }
        there.ends(0).await;
    }
}

/// I-WA12 `draining`: nothing new, and what is there goes on until its phase ends. To ask again for the
/// phase that it is in ends nothing.
#[tokio::test]
async fn a_workflow_of_a_draining_tenant_ends_with_its_phase() {
    let (holds, there) = Holds::with();
    let mine = there.declare(HERE).await;
    assert!(there.advance(HERE, mine, 5).await.expect("advanced"));
    holds.change(|now| now.state = OptOut::Draining);
    assert_eq!(there.try_declare(HERE, 0).await, Err(DISABLED.into()));
    there.svc.tick();
    assert!(there.is_known(HERE, mine));
    assert!(there.subscribe(HERE, mine).await.is_ok());
    assert!(!there.advance(HERE, mine, 5).await.expect("answered"));
    assert!(
        there.is_known(HERE, mine),
        "it asked for the phase it is in"
    );

    assert!(!there.advance(HERE, mine, 6).await.expect("answered"));
    assert!(!there.is_known(HERE, mine));
    assert_eq!(there.svc.active_workflows(), 0);
    let last = there.records(HERE).pop().expect("a record").1;
    let expected = "end-workflow: its phase was over, and the service is being switched off: ";
    assert_eq!(last, expected);
}

/// Who cannot tell what holds serves nobody, and ends nothing for good.
#[tokio::test]
async fn a_node_that_cannot_tell_serves_nobody() {
    let (holds, there) = Holds::with();
    let mine = there.declare(HERE).await;
    let known = holds.0.lock().expect("holds").take();
    let refused = there.try_declare(HERE, 0).await.expect_err("refused");
    assert!(refused.contains("cannot tell"), "{refused}");
    for refused in [
        there.advance(HERE, mine, 2).await.map(|_| ()),
        there.status(HERE, mine).await.map(|_| ()),
        there.end(HERE, mine).await,
        there.subscribe(HERE, mine).await.map(|_| ()),
    ] {
        assert_eq!(refused.expect_err("refused").code(), Code::Unavailable);
    }
    assert!(!there.is_known(HERE, mine));
    there.svc.tick();
    tokio::time::sleep(Duration::from_millis(50)).await;
    *holds.0.lock().expect("holds") = known;
    assert!(there.is_known(HERE, mine));
    assert!(there.advance(HERE, mine, 2).await.expect("goes on"));
}

/// I-WA7, I-WA18: the amounts hold from the next second on. What is there above them goes on.
#[tokio::test(start_paused = true)]
async fn an_amount_that_an_admin_changes_holds_from_the_next_second() {
    let (holds, there) = Holds::with();
    let second = || tokio::time::sleep(Duration::from_secs(1));
    let mine = there.declare(HERE).await;
    let other = there.declare(HERE).await;
    let _events = there.subscribe(HERE, mine).await.expect("subscribed");
    holds.change(|now| {
        now.budget.hints_per_sec = 2;
        now.budget.max_concurrent_workflows = 2;
        now.budget.max_phases_per_workflow = 3;
        now.budget.subscriptions = 1;
    });
    second().await;
    let tenants = there.svc.tenants();
    let hints = (0..5).map(|_| tenants.hint(Some(HERE), None, Ok(()), 0));
    assert_eq!(hints.flatten().count(), 2);
    let refused = there.try_declare(HERE, 0).await.expect_err("the third");
    assert!(refused.contains("BudgetExceeded"), "{refused}");
    let refused = there.subscribe(HERE, mine).await.err().expect("the second");
    assert_eq!(refused.code(), Code::ResourceExhausted);
    for (phase, is_taken) in [(2, true), (3, true), (4, false)] {
        assert_eq!(there.advance(HERE, mine, phase).await.ok(), Some(is_taken));
    }
    let last = there.records(HERE).pop().expect("a record");
    assert_eq!(last.0, AuditEventType::AdvisoryBudgetExceeded);

    holds.change(|now| now.budget.max_concurrent_workflows = 1);
    second().await;
    assert!(there.is_known(HERE, mine) && there.is_known(HERE, other));
    holds.change(|now| {
        now.budget.max_concurrent_workflows = 3;
        now.budget.max_phases_per_workflow = 4;
    });
    second().await;
    there.declare(HERE).await;
    assert_eq!(there.advance(HERE, mine, 4).await.ok(), Some(true));
}
