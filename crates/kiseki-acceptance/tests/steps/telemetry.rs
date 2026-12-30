//! Steps for the telemetry of the advisory service of a real server (ADR-021 §12, I-WA5).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cucumber::{given, then, when};
use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::native as np;
use kiseki_proto::v1::native::gateway_data_service_client::GatewayDataServiceClient;
use kiseki_proto::v1::telemetry_event::Body;
use kiseki_proto::v1::workflow_advisory_service_client::WorkflowAdvisoryServiceClient;
use tonic::transport::Channel;

use super::client_mount::OWNER;
use super::multi_node::cluster;
use super::native_gateway::{ctrl, dial_node, dial_port, ns_id};
use crate::KisekiWorld;

pub(super) const PATIENCE: Duration = Duration::from_secs(20);

/// The two tenants of a scenario.
#[derive(Default)]
pub struct Telemetry(pub(super) Vec<Tenant>);

pub(super) struct Tenant {
    pub(super) id: uuid::Uuid,
    /// What became of its hints, as it was told: accepted, throttled, invalid.
    hints: [u64; 3],
    pub(super) advisory: WorkflowAdvisoryServiceClient<Channel>,
    pub(super) workflow: pb::WorkflowCorrelation,
    events: Arc<Mutex<Vec<pb::TelemetryEvent>>>,
    /// Why it is told no more.
    pub(super) end: Arc<Mutex<Option<tonic::Status>>>,
}

impl std::fmt::Debug for Telemetry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} tenants", self.0.len())
    }
}

impl Tenant {
    /// The advisory service of `node`, for a job of `tenant`.
    pub(super) async fn service(
        w: &KisekiWorld,
        tenant: uuid::Uuid,
        node: u64,
    ) -> WorkflowAdvisoryServiceClient<Channel> {
        let cluster = cluster(w);
        let certs = cluster.mtls_certs().expect("an mTLS cluster");
        let cert = certs.mint_kiseki_tenant_cert(&tenant.to_string());
        let port = cluster.node(node).ports.grpc_advisory;
        let channel = dial_port(cluster, port, &cert.cert_pem, &cert.key_pem).await;
        WorkflowAdvisoryServiceClient::new(channel.expect("connected"))
    }

    pub(super) fn declaration() -> pb::DeclareWorkflowRequest {
        pb::DeclareWorkflowRequest {
            client_id: None,
            profile: pb::WorkloadProfile::AiTraining.into(),
            initial_phase_id: 1,
            initial_phase_tag: String::new(),
            ttl_seconds: 0,
        }
    }

    pub(super) async fn of(w: &KisekiWorld, tenant: uuid::Uuid) -> Self {
        let mut advisory = Self::service(w, tenant, 1).await;
        let declare = Self::declaration();
        let deadline = Instant::now() + PATIENCE;
        let made = loop {
            // The audit log may still start.
            match advisory.declare_workflow(declare.clone()).await {
                Ok(made) => break made.into_inner().outcome,
                Err(e) => assert!(Instant::now() < deadline, "declare: {e}"),
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        };
        let Some(pb::declare_workflow_response::Outcome::Success(made)) = made else {
            panic!("declare: {made:?}");
        };
        let workflow = named(made.workflow_ref);
        let events = follow(&mut advisory, workflow.clone()).await;
        let mut events = events.expect("subscribed");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let end = Arc::new(Mutex::new(None));
        let (told, ended) = (Arc::clone(&seen), Arc::clone(&end));
        tokio::spawn(async move {
            loop {
                match events.message().await {
                    Ok(Some(event)) => told.lock().expect("events").push(event),
                    Ok(None) => return,
                    Err(why) => {
                        *ended.lock().expect("the end") = Some(why);
                        return;
                    }
                }
            }
        });
        Self {
            id: tenant,
            hints: [0; 3],
            advisory,
            workflow,
            events: seen,
            end,
        }
    }

    pub(super) fn told(&self) -> Vec<pb::TelemetryEvent> {
        self.events.lock().expect("events").clone()
    }

    /// Waits until this is so of all it was told.
    pub(super) async fn until(&self, what: &str, is_so: impl Fn(&[pb::TelemetryEvent]) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !is_so(&self.told()) {
            assert!(
                Instant::now() < deadline,
                "not told {what}: {:?}",
                self.told()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

pub(super) fn named(workflow_ref: Option<pb::WorkflowRef>) -> pb::WorkflowCorrelation {
    pb::WorkflowCorrelation {
        workflow_ref,
        ..pb::WorkflowCorrelation::default()
    }
}

pub(super) async fn follow(
    advisory: &mut WorkflowAdvisoryServiceClient<Channel>,
    workflow: pb::WorkflowCorrelation,
) -> Result<tonic::Streaming<pb::TelemetryEvent>, tonic::Status> {
    let channels = [
        pb::TelemetryChannel::Backpressure,
        pb::TelemetryChannel::QosHeadroom,
    ];
    let asked = pb::SubscribeTelemetryRequest {
        correlation: Some(workflow),
        subscription: Some(pb::TelemetrySubscriptionOp {
            action: pb::telemetry_subscription_op::Action::Add.into(),
            channels: channels.map(Into::into).to_vec(),
        }),
    };
    Ok(advisory.subscribe_telemetry(asked).await?.into_inner())
}

#[given(regex = r"^a storage node with TLS that holds at most (\d+) MiB of unstored files$")]
async fn given_node(w: &mut KisekiWorld, mib: u32) {
    let certs = Arc::new(super::mtls_certs::MtlsCerts::generate(&[1]));
    let env = vec![("KISEKI_WRITE_MEMORY_MB".to_owned(), mib.to_string())];
    let start = super::cluster_harness::ClusterHarness::start_mtls_with;
    let cluster = start(1, certs, env).await.expect("start a node with TLS");
    let cluster = Arc::new(tokio::sync::Mutex::new(cluster));
    w.cluster.cluster_guard = Some(cluster.lock_owned().await);
}

#[given("two tenants that each have a workflow and get telemetry about it")]
async fn given_two(w: &mut KisekiWorld) {
    let other = uuid::Uuid::from_u128(0xB0B);
    let both = vec![Tenant::of(w, OWNER).await, Tenant::of(w, other).await];
    for tenant in &both {
        tenant.until("anything", |told| told.len() >= 2).await;
    }
    w.telemetry = Telemetry(both);
}

#[when(regex = r"^the first of them has written (\d+) MiB and more that are not stored yet$")]
async fn when_written(w: &mut KisekiWorld, mib: u64) {
    let cluster = cluster(w);
    let certs = cluster.mtls_certs().expect("an mTLS cluster");
    let cert = certs.mint_kiseki_tenant_cert(&OWNER.to_string());
    let channel = dial_node(cluster, 1, &cert.cert_pem, &cert.key_pem).await;
    let mut files = GatewayDataServiceClient::new(channel.expect("connected"));
    let control = || Some(ctrl(OrgId(OWNER), None, ""));
    let namespace = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, b"default");
    let namespace = ns_id(NamespaceId(namespace));
    let root = np::Node {
        kind: np::NodeKind::Root.into(),
        id: vec![],
    };
    let create = np::CreateRequest {
        control: control(),
        namespace_id: Some(namespace.clone()),
        parent: Some(root),
        name: "unstored".into(),
        mode: np::CreateMode::Open.into(),
        ..np::CreateRequest::default()
    };
    let made = files.create(create).await.expect("created").into_inner();
    let node = made.attr.expect("attributes").node;
    // The last part is half a MiB.
    for part in 0..=mib {
        let len = if part < mib { 1 << 20 } else { 1 << 19 };
        let write = np::WriteRequest {
            control: control(),
            namespace_id: Some(namespace.clone()),
            node: node.clone(),
            offset: part << 20,
            data: vec![7; len],
            stable: false,
        };
        files.write(write).await.expect("written");
    }
}

#[then("the first of them is told to slow down")]
async fn then_slow_down(w: &mut KisekiWorld) {
    let slow_down = |event: &pb::TelemetryEvent| {
        let Some(Body::Backpressure(signal)) = &event.body else {
            return false;
        };
        signal.severity() >= pb::BackpressureSeverity::Soft
    };
    let first = &w.telemetry.0[0];
    let is_told = |told: &[pb::TelemetryEvent]| told.iter().any(slow_down);
    first.until("to slow down", is_told).await;
}

#[then("the second is told the same as before")]
async fn then_the_same(w: &mut KisekiWorld) {
    let second = &w.telemetry.0[1];
    // Two of each channel more, so also of the time when the first one was told.
    let more = second.told().len() + 4;
    second.until("more", |told| told.len() >= more).await;
    let told = second.told();
    let (before, after) = told.split_at(2);
    for two in after.chunks_exact(2) {
        assert_eq!(two, before, "I-WA5: a neighbour's use has changed it");
    }
}

#[then(regex = r"^the node stops within (\d+) seconds although both still listen$")]
async fn then_stops(w: &mut KisekiWorld, seconds: u64) {
    for tenant in &w.telemetry.0 {
        let more = tenant.told().len() + 1;
        tenant.until("more", |told| told.len() >= more).await;
    }
    let cluster = w.cluster.cluster_guard.as_mut().expect("a cluster");
    let began = Instant::now();
    cluster.stop_node(1).await.expect("stopped");
    let took = began.elapsed();
    assert!(took < Duration::from_secs(seconds), "it took {took:?}");
}

/// What the server's metrics say about workflows.
pub(super) async fn metrics(w: &KisekiWorld) -> Vec<(String, f64)> {
    let url = cluster(w).node(1).admin_url("metrics");
    let text = reqwest::get(url).await.expect("metrics").text().await;
    let text = text.expect("text");
    let lines = text.lines().filter(|line| !line.starts_with('#'));
    let lines = lines.filter(|line| line.contains("workflow") || line.contains("advisory"));
    let split = lines.filter_map(|line| line.rsplit_once(' '));
    let values = split.map(|(name, value)| (name.to_owned(), value.parse().expect("a number")));
    values.collect()
}

#[then("what the second is told of the first one's workflow is what it is told of none")]
async fn then_none(w: &mut KisekiWorld) {
    let handle = uuid::Uuid::new_v4().as_bytes().to_vec();
    let none = named(Some(pb::WorkflowRef { handle }));
    let theirs = w.telemetry.0[0].workflow.clone();
    let mut answers = Vec::new();
    let mut changes = Vec::new();
    for workflow in [theirs, none] {
        let mut advisory = w.telemetry.0[1].advisory.clone();
        let before = metrics(w).await;
        let correlation = Some(workflow.clone());
        let status = pb::GetWorkflowStatusRequest {
            correlation: correlation.clone(),
        };
        let advance = pb::PhaseAdvanceRequest {
            correlation: correlation.clone(),
            next_phase_id: 2,
            next_phase_tag: String::new(),
        };
        let end = pb::EndWorkflowRequest { correlation };
        let told = [
            advisory.get_workflow_status(status).await.err(),
            advisory.phase_advance(advance).await.err(),
            follow(&mut advisory, workflow).await.err(),
            advisory.end_workflow(end).await.err(),
        ];
        answers.push(told.map(|told| {
            let told = told.expect("served with a workflow that it does not have");
            (told.code(), told.message().to_owned())
        }));
        let after = metrics(w).await.into_iter().map(|(name, now)| {
            let was = before.iter().find(|(of, _)| *of == name);
            (name, now - was.map_or(0.0, |(_, was)| *was))
        });
        changes.push(after.collect::<Vec<_>>());
    }
    assert_eq!(answers[0], answers[1], "I-WA6");
    assert_eq!(answers[0][0].0, tonic::Code::NotFound);
    assert_eq!(changes[0], changes[1], "I-WA6: in the metrics");
    // It is still there for its owner.
    let first = &mut w.telemetry.0[0];
    let correlation = Some(first.workflow.clone());
    let status = pb::GetWorkflowStatusRequest { correlation };
    let still = first.advisory.get_workflow_status(status).await;
    still.expect("the first one's workflow has ended");
}

/// How many a tenant may send in a second (`BudgetConfig::hints_per_sec` of a server).
const A_SECOND: usize = 100;

impl Tenant {
    /// Sends `many` hints one after the other, the last one too large, and counts what it is told.
    async fn say(&mut self, many: usize) {
        use pb::advisory_client_message::Payload;
        let large = pb::PrefetchHint {
            hint_id: vec![1; 1000],
            ..pb::PrefetchHint::default()
        };
        let hint = |hint| pb::AdvisoryClientMessage {
            correlation: Some(self.workflow.clone()),
            payload: Some(Payload::Prefetch(hint)),
        };
        let mut all = vec![hint(pb::PrefetchHint::default()); many - 1];
        all.push(hint(large));
        let said = futures::stream::iter(all);
        let answers = self.advisory.advisory_stream(said).await;
        let mut answers = answers.expect("a stream").into_inner();
        while let Some(answer) = answers.message().await.expect("an answer") {
            let Some(pb::advisory_server_message::Payload::HintAck(ack)) = answer.payload else {
                panic!("{answer:?}");
            };
            let at = match ack.outcome() {
                pb::hint_ack::Outcome::Accepted => 0,
                pb::hint_ack::Outcome::Throttled => 1,
                _ => 2,
            };
            self.hints[at] += 1;
        }
    }

    /// What its records say about hints: for each workflow what became of how many.
    fn on_record(&self, w: &KisekiWorld) -> Result<BTreeMap<String, [u64; 3]>, String> {
        let mut all = BTreeMap::<String, [u64; 3]>::new();
        for record in super::identity::records::trail(w, self.id)?.records {
            if record["operation"] != "hint" {
                continue;
            }
            assert_eq!(record["surface"], "advisory");
            let at = ["done", "unavailable", "invalid"];
            let at = at.iter().position(|outcome| record["outcome"] == *outcome);
            let at = at.unwrap_or_else(|| panic!("{record}"));
            let of = record["workflow"].as_str().expect("a workflow");
            let number = record["hints"].as_u64().expect("a number");
            all.entry(of.to_owned()).or_default()[at] += number;
        }
        Ok(all)
    }
}

#[when("each of them sends more hints in a second than it may")]
async fn when_too_many(w: &mut KisekiWorld) {
    let [first, second] = &mut w.telemetry.0[..] else {
        panic!("two tenants");
    };
    // Not the same number, or one could have the other's.
    tokio::join!(first.say(4 * A_SECOND), second.say(5 * A_SECOND));
    for tenant in [first, second] {
        let [accepted, throttled, invalid] = tenant.hints;
        assert!(accepted > 0 && throttled > 0, "{:?}", tenant.hints);
        assert!(invalid <= 1);
    }
}

#[then("the records of each say how many of its own hints were accepted and throttled")]
async fn then_counted(w: &mut KisekiWorld) {
    for tenant in &w.telemetry.0 {
        let handle = &tenant.workflow.workflow_ref.as_ref().expect("named").handle;
        let handle = uuid::Uuid::from_slice(handle).expect("sixteen bytes");
        let wanted = BTreeMap::from([(handle.to_string(), tenant.hints)]);
        let deadline = Instant::now() + 3 * PATIENCE;
        loop {
            let told = tenant.on_record(w);
            if told.as_ref() == Ok(&wanted) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "I-WA8: {told:?} and not {wanted:?}"
            );
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}
