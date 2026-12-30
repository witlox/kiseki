//! The streams of the advisory service over real connections (ADR-021 §12 D4 to D7): gRPC, and
//! the TCP listener with TLS.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kiseki_advisory::bounds::{Compositions, CompositionsSlot, Unknown};
use kiseki_advisory::budget::BudgetConfig;
use kiseki_advisory::counting::{Counts, RecorderSlot};
use kiseki_advisory::grpc::{AdvisoryGrpc, Caller, CallerTenant, CallerUntil, MESSAGE_MAX};
use kiseki_advisory::rules::{Rules, RulesSlot};
use kiseki_advisory::stream::{run_advisory_stream_server, Tls};
use kiseki_advisory::tenants::{Limits, Tenants};
use kiseki_advisory::WorkflowTable;
use kiseki_audit::operations::record::{Operation, Outcome, Surface};
use kiseki_audit::operations::recorder::Recorder;
use kiseki_audit::AuditOps as _;
use kiseki_common::advisory::{InForce, OptOut, Priority, Profiles, WorkloadProfile};
use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::advisory_client_message::Payload;
use kiseki_proto::v1::advisory_server_message::Payload as Answer;
use kiseki_proto::v1::workflow_advisory_service_client::WorkflowAdvisoryServiceClient;
use kiseki_proto::v1::workflow_advisory_service_server::WorkflowAdvisoryServiceServer;
use kiseki_proto::v1::{
    declare_workflow_response, hint_ack, telemetry_subscription_op::Action, AdvisoryClientMessage,
    AdvisoryErrorCode, AdvisoryServerMessage, CollectiveAnnouncement, CompositionId,
    DeclareWorkflowRequest, PoolHandle, PrefetchHint, PrefetchTuple, SubscribeTelemetryRequest,
    TelemetryChannel, TelemetrySubscriptionOp, WorkflowCorrelation, WorkflowRef,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tonic::transport::Channel;
use tonic::{Code, Request, Status};

const HERE: OrgId = OrgId(uuid::Uuid::from_u128(0xA11CE));
const OTHER: OrgId = OrgId(uuid::Uuid::from_u128(0xB0B));
const SOON: Duration = Duration::from_secs(5);

fn budget(hints_per_sec: u32) -> BudgetConfig {
    BudgetConfig {
        hints_per_sec,
        max_concurrent_workflows: 10,
        max_phases_per_workflow: 50,
        ..BudgetConfig::default()
    }
}

fn tenants(hints_per_sec: u32) -> Arc<Tenants> {
    Tenants::new(Limits::default(), RulesSlot::fixed(budget(hints_per_sec)))
}

struct NoUse;

impl kiseki_advisory::served::OwnUse for NoUse {
    fn held_by(&self, tenants: &[OrgId]) -> Vec<u64> {
        vec![0; tenants.len()]
    }
    fn share(&self) -> u64 {
        1000
    }
}

/// Stands in for the server's look at the certificate: the tests say who asks in the metadata.
#[allow(clippy::result_large_err, clippy::unnecessary_wraps)] // tonic's signature
fn who_asks(mut request: Request<()>) -> Result<Request<()>, Status> {
    let said = |name: &str| {
        let said = request.metadata().get(name)?.to_str().ok()?;
        Some(said.to_owned())
    };
    let tenant = said("tenant").and_then(|of| of.parse().ok());
    let until = said("until").and_then(|ms| ms.parse().ok());
    if let Some(tenant) = tenant {
        request.extensions_mut().insert(CallerTenant(OrgId(tenant)));
    }
    if let Some(until) = until {
        request.extensions_mut().insert(CallerUntil(until));
    }
    Ok(request)
}

fn by<T>(who: OrgId, until: Option<u64>, asked: T) -> Request<T> {
    let mut request = Request::new(asked);
    let tenant = who.0.to_string().parse().expect("metadata");
    request.metadata_mut().insert("tenant", tenant);
    if let Some(until) = until {
        let until = until.to_string().parse().expect("metadata");
        request.metadata_mut().insert("until", until);
    }
    request
}

type Client = WorkflowAdvisoryServiceClient<Channel>;

struct There {
    svc: AdvisoryGrpc,
    audit: Arc<kiseki_audit::store::AuditLog>,
    client: Client,
    recorder: Arc<Recorder>,
    stop: tokio::sync::oneshot::Sender<()>,
    server: tokio::task::JoinHandle<()>,
}

impl There {
    async fn new() -> Self {
        Self::with(budget(100), Limits::default()).await
    }

    async fn with(budget: BudgetConfig, limits: Limits) -> Self {
        Self::under(RulesSlot::fixed(budget), limits).await
    }

    async fn under(rules: RulesSlot, limits: Limits) -> Self {
        Self::knowing(CompositionsSlot::default(), rules, limits).await
    }

    async fn knowing(named: CompositionsSlot, rules: RulesSlot, limits: Limits) -> Self {
        let own_use = kiseki_advisory::served::OwnUseSlot::default();
        let _ = own_use.set(Arc::new(NoUse));
        let audit = Arc::new(kiseki_audit::store::AuditLog::new());
        let slot = kiseki_advisory::grpc::AuditSlot::default();
        assert!(slot.set(Arc::clone(&audit) as _).is_ok());
        let recorder = Recorder::new(1000, 0, 0, now_ms);
        let counts = Counts {
            to: RecorderSlot::default(),
            unnamed: OTHER,
        };
        let _ = counts.to.set(Arc::clone(&recorder));
        let svc = AdvisoryGrpc::with_table(Arc::new(Mutex::new(WorkflowTable::under(rules))))
            .with_limits(limits)
            .with_counts(counts)
            .with_audit_slot(slot)
            .with_compositions(named)
            .with_own_use(own_use);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await;
        let listener = listener.expect("bound");
        let addr = listener.local_addr().expect("an address");
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let (serving, stopping) = (svc.clone(), svc.clone());
        let server = tokio::spawn(async move {
            let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
            let service = WorkflowAdvisoryServiceServer::new(serving);
            let service = service.max_decoding_message_size(MESSAGE_MAX);
            let service = tonic::service::interceptor::InterceptedService::new(service, who_asks);
            let shutdown = async move {
                let _ = stopped.await;
                stopping.stop();
            };
            let server = tonic::transport::Server::builder().add_service(service);
            let until_stopped = server.serve_with_incoming_shutdown(incoming, shutdown);
            until_stopped.await.expect("served");
        });
        let client = Client::connect(format!("http://{addr}")).await;
        Self {
            svc,
            audit,
            recorder,
            client: client.expect("connected"),
            stop,
            server,
        }
    }

    /// What the audit log says of `who`, without the ids of workflows.
    fn records(&self, who: OrgId) -> Vec<String> {
        let all = self.audit.query(&kiseki_audit::store::AuditQuery {
            tenant_id: Some(who),
            from: kiseki_common::ids::SequenceNumber(0),
            limit: 1000,
            event_type: Some(kiseki_audit::AuditEventType::AdvisoryWorkflow),
        });
        let all = all.into_iter().map(|e| e.description.into_string());
        all.map(|text| match text.split_once("workflow=") {
            Some((before, after)) => format!("{before}{}", &after[32..]),
            None => text,
        })
        .collect()
    }

    async fn declare(&mut self, who: OrgId) -> WorkflowRef {
        let asked = DeclareWorkflowRequest {
            client_id: None,
            profile: 1,
            initial_phase_id: 1,
            initial_phase_tag: String::new(),
            ttl_seconds: 0,
        };
        let made = self.client.declare_workflow(by(who, None, asked)).await;
        match made.expect("declared").into_inner().outcome {
            Some(declare_workflow_response::Outcome::Success(made)) => {
                made.workflow_ref.expect("a reference")
            }
            other => panic!("{other:?}"),
        }
    }

    /// Opens a stream whose first message names `of`.
    async fn stream(&mut self, who: OrgId, until: Option<u64>, of: &WorkflowRef) -> Open {
        let (say, said) = tokio::sync::mpsc::channel(8);
        say.send(hint(Some(of))).await.expect("said");
        let said = tokio_stream::wrappers::ReceiverStream::new(said);
        let answers = self.client.advisory_stream(by(who, until, said)).await;
        Open {
            say,
            answers: answers.map(tonic::Response::into_inner),
        }
    }
}

struct Open {
    say: tokio::sync::mpsc::Sender<AdvisoryClientMessage>,
    answers: Result<tonic::Streaming<AdvisoryServerMessage>, Status>,
}

impl Open {
    /// The next answer: `None` if there is none and the stream ends.
    async fn next(&mut self) -> Result<Option<hint_ack::Outcome>, Status> {
        let answers = self.answers.as_mut().map_err(|refused| refused.clone())?;
        let next = tokio::time::timeout(SOON, answers.message()).await;
        let next = next.expect("in time")?;
        Ok(next.map(|answer| match answer.payload {
            Some(Answer::HintAck(ack)) => ack.outcome(),
            other => panic!("{other:?}"),
        }))
    }
}

fn hint(of: Option<&WorkflowRef>) -> AdvisoryClientMessage {
    AdvisoryClientMessage {
        correlation: Some(WorkflowCorrelation {
            workflow_ref: of.cloned(),
            ..Default::default()
        }),
        payload: Some(Payload::Prefetch(PrefetchHint::default())),
    }
}

fn none() -> WorkflowRef {
    WorkflowRef {
        handle: vec![7; 16],
    }
}

fn told(answer: Result<Option<hint_ack::Outcome>, Status>) -> (Code, String) {
    let status = answer.expect_err("served");
    (status.code(), status.message().to_owned())
}

#[tokio::test]
async fn each_message_of_a_stream_names_the_callers_own_workflow() {
    let mut there = There::new().await;
    let mine = there.declare(HERE).await;
    let another = there.declare(HERE).await;
    let theirs = there.declare(OTHER).await;

    let mut first = Vec::new();
    for of in [&theirs, &none()] {
        first.push(told(there.stream(HERE, None, of).await.next().await));
    }
    assert_eq!(first[0], first[1]);
    assert_eq!(first[0].0, Code::NotFound);

    for later in [Some(&another), Some(&theirs), Some(&none()), None] {
        let mut open = there.stream(HERE, None, &mine).await;
        let accepted = Some(hint_ack::Outcome::Accepted);
        assert_eq!(open.next().await.expect("served"), accepted);
        open.say.send(hint(Some(&mine))).await.expect("said");
        assert_eq!(open.next().await.expect("served"), accepted);
        open.say.send(hint(later)).await.expect("said");
        assert_eq!(told(open.next().await), first[0], "{later:?}");
    }
}

#[tokio::test]
async fn a_stream_ends_with_the_certificate_also_if_it_says_nothing() {
    let mut there = There::new().await;
    let mine = there.declare(HERE).await;
    // Each of them ends at another part of a millisecond.
    let mut open = Vec::new();
    for _ in 0..40 {
        open.push(there.stream(HERE, Some(now_ms() + 700), &mine).await);
        tokio::time::sleep(Duration::from_micros(300)).await;
    }
    for mut open in open {
        assert!(open.next().await.expect("served").is_some());
        assert_eq!(told(open.next().await).0, Code::Unauthenticated);
    }
}

fn now_ms() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    u64::try_from(now.expect("after 1970").as_millis()).expect("fits")
}

#[tokio::test]
async fn a_tenant_has_a_limited_number_of_streams_over_grpc_too() {
    let few = Limits {
        streams: 2,
        ..Limits::default()
    };
    let mut there = There::with(budget(100), few).await;
    let mine = there.declare(HERE).await;
    let theirs = there.declare(OTHER).await;
    let mut open = Vec::new();
    for _ in 0..2 {
        open.push(there.stream(HERE, None, &mine).await);
        assert!(open.last_mut().expect("one").next().await.is_ok());
    }
    let refused = there.stream(HERE, None, &mine).await.next().await;
    assert_eq!(told(refused).0, Code::ResourceExhausted);
    assert!(there
        .stream(OTHER, None, &theirs)
        .await
        .next()
        .await
        .is_ok());
    drop(open);
    let deadline = std::time::Instant::now() + SOON;
    while there.stream(HERE, None, &mine).await.next().await.is_err() {
        assert!(std::time::Instant::now() < deadline, "no place is free");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn open_streams_do_not_keep_the_server_from_stopping() {
    let mut there = There::new().await;
    let mine = there.declare(HERE).await;
    let mut open = there.stream(HERE, None, &mine).await;
    assert!(open.next().await.expect("served").is_some());
    let asked = SubscribeTelemetryRequest {
        correlation: hint(Some(&mine)).correlation,
        subscription: Some(TelemetrySubscriptionOp {
            action: Action::Add.into(),
            channels: vec![TelemetryChannel::Backpressure.into()],
        }),
    };
    let events = there.client.subscribe_telemetry(by(HERE, None, asked));
    let mut events = events.await.expect("subscribed").into_inner();
    there.svc.tick();
    assert!(events.message().await.expect("served").is_some());

    there.stop.send(()).expect("it runs");
    let stopped = tokio::time::timeout(SOON, there.server).await;
    stopped.expect("it waits for the streams").expect("stopped");
    assert_eq!(told(open.next().await).0, Code::Unavailable);
    let end = events.message().await.expect_err("goes on");
    assert_eq!(end.code(), Code::Unavailable);
}

/// I-WA16: a hint that is too large is refused whole, and on record. What the client calls
/// it does not come back at any length.
#[tokio::test]
async fn a_hint_has_a_size() {
    // The longest numbers, because the size of a message is what this is about.
    let all = BudgetConfig {
        prefetch_bytes_per_sec: u64::MAX,
        ..budget(100)
    };
    let mut there = There::with(all, Limits::default()).await;
    let mine = there.declare(HERE).await;
    let tuple = PrefetchTuple {
        composition: Some(CompositionId {
            value: uuid::Uuid::max().to_string(),
        }),
        offset: u64::MAX,
        length: u64::MAX,
    };
    let prefetch = |tuples, id: usize| {
        Payload::Prefetch(PrefetchHint {
            hint_id: vec![7; id],
            tuples: vec![tuple.clone(); tuples],
        })
    };
    // Of these bytes 18 are the id, and 6 are around the pool's name.
    let announced = |bytes: usize| {
        Payload::CollectiveAnnouncement(CollectiveAnnouncement {
            hint_id: vec![7; 16],
            target_pool: Some(PoolHandle {
                value: vec![1; bytes - 18 - 6],
            }),
            ..Default::default()
        })
    };
    let mut open = there.stream(HERE, None, &mine).await;
    assert!(open.next().await.expect("served").is_some());
    let recorded = || {
        there.audit.query(&kiseki_audit::store::AuditQuery {
            tenant_id: Some(HERE),
            from: kiseki_common::ids::SequenceNumber(0),
            limit: 100,
            event_type: Some(kiseki_audit::AuditEventType::AdvisoryBudgetExceeded),
        })
    };
    let mut refused = 0;
    for (payload, fits) in [
        (prefetch(4096, 16), true),
        (prefetch(4097, 16), false),
        (prefetch(1, 17), false),
        (announced(4096), true),
        (announced(4097), false),
    ] {
        let mut said = hint(Some(&mine));
        said.payload = Some(payload);
        open.say.send(said).await.expect("said");
        let answers = open.answers.as_mut().expect("open");
        let answer = answers.message().await.expect("served").expect("an answer");
        let Some(Answer::HintAck(ack)) = answer.payload else {
            panic!("no answer to a hint")
        };
        assert_eq!(ack.hint_id, vec![7; 16]);
        let code = ack
            .error
            .as_ref()
            .map(kiseki_proto::v1::AdvisoryError::code);
        if fits {
            assert_eq!((ack.outcome(), code), (hint_ack::Outcome::Accepted, None));
        } else {
            refused += 1;
            let too_large = Some(AdvisoryErrorCode::HintTooLarge);
            assert_eq!(
                (ack.outcome(), code),
                (hint_ack::Outcome::Rejected, too_large)
            );
        }
        assert_eq!(recorded().len(), refused);
    }

    // One that goes on does not fill the audit log.
    for _ in 0..60 {
        let mut said = hint(Some(&mine));
        said.payload = Some(prefetch(1, 17));
        open.say.send(said).await.expect("said");
        open.next().await.expect("served").expect("an answer");
    }
    let more = recorded().len() - refused;
    assert!((1..60).contains(&more), "{more} records");

    // It is not even read to its end.
    let mut said = hint(Some(&mine));
    said.payload = Some(prefetch(0, MESSAGE_MAX));
    open.say.send(said).await.expect("said");
    assert_eq!(told(open.next().await).0, Code::OutOfRange);
}

// The TCP listener.

struct Certificates {
    config: Arc<rustls::ServerConfig>,
    ca: rcgen::CertifiedIssuer<'static, rcgen::KeyPair>,
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

type Chain = (
    Vec<rustls::pki_types::CertificateDer<'static>>,
    rustls::pki_types::PrivateKeyDer<'static>,
);

impl Certificates {
    fn new() -> Self {
        let mut of_ca = rcgen::CertificateParams::new(vec![]).expect("parameters");
        of_ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().expect("a key");
        let ca = rcgen::CertifiedIssuer::self_signed(of_ca, key).expect("a CA");
        let (chain, key) = signed(&ca, "localhost");
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots(&ca)),
            provider(),
        );
        let config = rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .expect("versions")
            .with_client_cert_verifier(verifier.build().expect("a verifier"))
            .with_single_cert(chain, key)
            .expect("a certificate");
        let config = Arc::new(config);
        Self { config, ca }
    }

    /// A connection with a certificate for `name`.
    async fn connect(
        &self,
        to: SocketAddr,
        name: &str,
    ) -> impl AsyncReadExt + AsyncWriteExt + Unpin {
        let (chain, key) = signed(&self.ca, name);
        let config = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .expect("versions")
            .with_root_certificates(roots(&self.ca))
            .with_client_auth_cert(chain, key)
            .expect("a certificate");
        let tcp = TcpStream::connect(to).await.expect("connected");
        let to = "localhost".try_into().expect("a name");
        let tls = tokio_rustls::TlsConnector::from(Arc::new(config)).connect(to, tcp);
        tls.await.expect("the server's half of the handshake")
    }
}

fn roots(ca: &rcgen::CertifiedIssuer<'static, rcgen::KeyPair>) -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca.as_ref().der().clone()).expect("a CA");
    roots
}

fn signed(ca: &rcgen::CertifiedIssuer<'static, rcgen::KeyPair>, name: &str) -> Chain {
    let key = rcgen::KeyPair::generate().expect("a key");
    let of = rcgen::CertificateParams::new(vec![name.to_owned()]).expect("parameters");
    let made = of.signed_by(&key, ca).expect("signed");
    let key = rustls::pki_types::PrivateKeyDer::try_from(key.serialize_der());
    (vec![made.der().clone()], key.expect("a key"))
}

/// Stands in for the server's look at the certificate.
fn whose(certificate: &[u8]) -> Option<Caller> {
    let names = |name: &[u8]| certificate.windows(name.len()).any(|part| part == name);
    let tenant = match () {
        () if names(b"here") => HERE,
        () if names(b"other") => OTHER,
        () => return None,
    };
    let until_ms = names(b"soon").then(|| now_ms() + 700);
    Some(Caller {
        tenant: Some(tenant),
        until_ms,
    })
}

async fn listens(tenants: &Arc<Tenants>, tls: Option<Tls>) -> SocketAddr {
    let free = std::net::TcpListener::bind("127.0.0.1:0").expect("bound");
    let addr = free.local_addr().expect("an address");
    drop(free);
    tokio::spawn(run_advisory_stream_server(addr, Arc::clone(tenants), tls));
    let deadline = std::time::Instant::now() + SOON;
    while TcpStream::connect(addr).await.is_err() {
        assert!(std::time::Instant::now() < deadline, "nobody listens");
        tokio::task::yield_now().await;
    }
    addr
}

/// The answer to one hint, or `None` if the connection has ended.
async fn hinted(on: &mut (impl AsyncReadExt + AsyncWriteExt + Unpin)) -> Option<String> {
    said(
        on,
        br#"{"type":"prefetch","file_id":1,"offset":0,"length":1}"#,
    )
    .await
}

/// Sends this, and gives the answer.
async fn said(on: &mut (impl AsyncReadExt + AsyncWriteExt + Unpin), what: &[u8]) -> Option<String> {
    let len = u32::try_from(what.len()).expect("fits").to_be_bytes();
    on.write_all(&[&len[..], what].concat()).await.ok()?;
    on.flush().await.ok()?;
    let len = on.read_u32().await.ok()?;
    let mut answer = vec![0; len as usize];
    on.read_exact(&mut answer).await.ok()?;
    Some(String::from_utf8(answer).expect("text"))
}

#[tokio::test]
async fn the_tcp_stream_counts_for_the_tenant_of_the_certificate() {
    let certificates = Certificates::new();
    // None of them comes back within the test.
    let tenants = tenants(3);
    let tls = Tls {
        config: Arc::clone(&certificates.config),
        caller: whose,
    };
    let addr = listens(&tenants, Some(tls)).await;
    let mut here = certificates.connect(addr, "here").await;
    let accepted = |answer: Option<String>| answer.expect("an answer").contains("true");
    let mut last = true;
    for _ in 0..4 {
        last = accepted(hinted(&mut here).await);
    }
    assert!(!last, "its hints of this second are used up");
    assert!(
        tenants.hint(Some(HERE), None, Ok(()), 0).is_err(),
        "over gRPC too"
    );
    let mut other = certificates.connect(addr, "other").await;
    assert!(accepted(hinted(&mut other).await));

    let mut nobody = certificates.connect(addr, "nobody").await;
    assert_eq!(hinted(&mut nobody).await, None, "it names no tenant");
}

/// Whoever sends empty messages, which count for nothing, holds its place no longer than others.
#[tokio::test]
async fn a_tcp_stream_ends_with_the_certificate_whatever_it_says() {
    let certificates = Certificates::new();
    let tls = Tls {
        config: Arc::clone(&certificates.config),
        caller: whose,
    };
    let addr = listens(&tenants(100), Some(tls)).await;
    let mut here = certificates.connect(addr, "here-soon").await;
    assert!(hinted(&mut here).await.is_some());
    let ends = async {
        // Without a pause, in which the server would find that the time is over.
        while here.write_all(&[0; 1 << 12]).await.is_ok() && here.flush().await.is_ok() {}
    };
    let ended = tokio::time::timeout(SOON, ends).await;
    ended.expect("it goes on without a certificate");
}

/// Whoever has no certificate does not keep those out who have one.
#[tokio::test]
async fn silent_connections_of_one_address_leave_room_for_another() {
    let certificates = Certificates::new();
    let tls = Tls {
        config: Arc::clone(&certificates.config),
        caller: whose,
    };
    let addr = listens(&tenants(100), Some(tls)).await;
    let mut silent = Vec::new();
    for _ in 0..300 {
        let from = tokio::net::TcpSocket::new_v4().expect("a socket");
        from.bind("127.0.0.2:0".parse().expect("an address"))
            .expect("bound");
        silent.push(from.connect(addr).await.expect("connected"));
    }
    let mut here = certificates.connect(addr, "here").await;
    assert!(hinted(&mut here).await.is_some());
}

/// Reads until the other side closes the connection.
async fn closed(mut connection: TcpStream) -> Duration {
    let began = tokio::time::Instant::now();
    let read = connection.read(&mut [0; 8]).await;
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    began.elapsed()
}

#[tokio::test(start_paused = true)]
async fn whoever_says_nothing_loses_the_connection() {
    let certificates = Certificates::new();
    let tls = Tls {
        config: Arc::clone(&certificates.config),
        caller: whose,
    };
    let tenants = tenants(3);
    let with_tls = listens(&tenants, Some(tls)).await;
    let silent = TcpStream::connect(with_tls).await.expect("connected");
    assert_eq!(closed(silent).await.as_secs(), 10, "no handshake");

    let plain = listens(&tenants, None).await;
    let silent = TcpStream::connect(plain).await.expect("connected");
    assert_eq!(closed(silent).await.as_secs(), 600, "no message");
    let mut half = TcpStream::connect(plain).await.expect("connected");
    half.write_all(&1000_u32.to_be_bytes()).await.expect("sent");
    assert_eq!(closed(half).await.as_secs(), 5, "half a message");
}

#[tokio::test]
async fn a_tenant_has_a_limited_number_of_streams() {
    let few = Limits {
        streams: 2,
        ..Limits::default()
    };
    let tenants = Tenants::new(few, RulesSlot::fixed(budget(1000)));
    let held: Vec<_> = (0..2)
        .map(|_| tenants.stream(None).expect("free"))
        .collect();
    let addr = listens(&tenants, None).await;
    let mut third = TcpStream::connect(addr).await.expect("connected");
    assert_eq!(hinted(&mut third).await, None);
    assert!(tenants.stream(Some(HERE)).is_some(), "another tenant's");
    drop(held);
    let mut again = TcpStream::connect(addr).await.expect("connected");
    assert!(hinted(&mut again).await.is_some());
}

/// The hints on record since the last time: whose, of which workflow, how they ended, how many.
fn hints_on_record(there: &There) -> Vec<(OrgId, Option<Vec<u8>>, Outcome, u64)> {
    let mut all = Vec::new();
    for r in there.recorder.take().records {
        assert_eq!(
            (r.surface, r.operation),
            (Surface::Advisory, Operation::Hint)
        );
        assert!(r.who.identity.is_none() && r.object.is_none());
        let of = r.workflow.map(|of| of.as_bytes().to_vec());
        all.push((r.tenant, of, r.outcome, r.bytes));
    }
    all.sort_by_key(|(whose, of, outcome, _)| (whose.0, of.clone(), outcome.name()));
    all
}

/// I-WA8: how many hints of each workflow were taken, throttled and refused in a second is on
/// record in the tenant's own trail, exactly.
#[tokio::test]
async fn the_hints_of_a_second_are_counted_exactly() {
    // A slow machine needs more than the second, and then the budget is a new one.
    for _ in 0..20 {
        if are_counted_in_a_second().await {
            return;
        }
    }
    panic!("never within a second");
}

async fn are_counted_in_a_second() -> bool {
    let began = std::time::Instant::now();
    let mut there = There::with(budget(5), Limits::default()).await;
    let mine = there.declare(HERE).await;
    let another = there.declare(HERE).await;
    let theirs = there.declare(OTHER).await;
    let accepted = hint_ack::Outcome::Accepted;

    let mut open = there.stream(HERE, None, &mine).await;
    assert_eq!(open.next().await.expect("served"), Some(accepted));
    let mut large = hint(Some(&mine));
    large.payload = Some(Payload::Prefetch(PrefetchHint {
        hint_id: vec![0; 1000],
        ..Default::default()
    }));
    open.say.send(large).await.expect("said");
    let _ = open.next().await.expect("served");
    let mut second = there.stream(HERE, None, &another).await;
    let _ = second.next().await.expect("served");
    for _ in 0..6 {
        open.say.send(hint(Some(&mine))).await.expect("said");
        let _ = open.next().await.expect("served");
    }
    let mut other = there.stream(OTHER, None, &theirs).await;
    assert_eq!(other.next().await.expect("served"), Some(accepted));

    if began.elapsed() >= Duration::from_secs(1) {
        return false;
    }
    assert_eq!(hints_on_record(&there), vec![], "before the second is over");
    there.svc.tick();
    let id = |of: &WorkflowRef| Some(of.handle.clone());
    let mut wanted = vec![
        (HERE, id(&mine), Outcome::Done, 3),
        (HERE, id(&mine), Outcome::Invalid, 1),
        (HERE, id(&mine), Outcome::Unavailable, 4),
        (HERE, id(&another), Outcome::Done, 1),
        (OTHER, id(&theirs), Outcome::Done, 1),
    ];
    wanted.sort_by_key(|(whose, of, outcome, _)| (whose.0, of.clone(), outcome.name()));
    assert_eq!(hints_on_record(&there), wanted);
    there.svc.tick();
    assert_eq!(hints_on_record(&there), vec![], "a second without hints");
    open.say.send(hint(Some(&mine))).await.expect("said");
    let _ = open.next().await.expect("served");
    there.svc.stop();
    assert_eq!(hints_on_record(&there).len(), 1, "of the last second too");
    true
}

/// A node that stops tells nobody that a hint was taken that it does not count any more.
#[tokio::test]
async fn a_node_that_has_stopped_takes_no_hint() {
    let there = There::new().await;
    let tenants = there.svc.tenants();
    let mut stream = TcpStream::connect(listens(&tenants, None).await)
        .await
        .expect("connected");
    let taken = hinted(&mut stream).await.expect("an answer");
    assert!(taken.contains("true"), "{taken}");
    there.svc.stop();
    assert_eq!(
        hints_on_record(&there),
        vec![(OTHER, None, Outcome::Done, 1)]
    );
    let refused = hinted(&mut stream).await.expect("an answer");
    assert!(refused.contains("the node stops"), "{refused}");
    there.svc.tick();
    assert_eq!(hints_on_record(&there), vec![]);
}

/// While the hints of a second are being recorded, a node that stops waits for that.
#[test]
fn none_is_lost_between_the_last_second_and_the_stop() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for _ in 0..20 {
        let begun = Arc::new(AtomicBool::new(false));
        let asked = Arc::clone(&begun);
        // It is asked for the time of each record.
        let recorder = Recorder::new(1000, 0, 0, move || {
            asked.store(true, Ordering::SeqCst);
            now_ms()
        });
        begun.store(false, Ordering::SeqCst);
        let counts = Counts {
            to: RecorderSlot::default(),
            unnamed: OTHER,
        };
        let _ = counts.to.set(Arc::clone(&recorder));
        let svc = AdvisoryGrpc::new(budget(100)).with_counts(counts);
        for who in 0..900 {
            let who = Some(OrgId(uuid::Uuid::from_u128(who)));
            svc.tenants().hint(who, None, Ok(()), 0).expect("taken");
        }
        let ticks = svc.clone();
        let tick = std::thread::spawn(move || ticks.tick());
        while !begun.load(Ordering::SeqCst) {
            std::hint::spin_loop();
        }
        svc.stop();
        let on_record = recorder.take().records.len();
        tick.join().expect("ticked");
        assert_eq!(on_record, 900, "the others came after the stop");
    }
}

/// What has no payload, or no type, is no hint, and is counted as such.
#[tokio::test]
async fn what_is_no_hint_is_counted_as_none() {
    let mut there = There::new().await;
    let mine = there.declare(HERE).await;
    let mut open = there.stream(HERE, None, &mine).await;
    let _ = open.next().await.expect("served");
    there.svc.tick();
    let _ = hints_on_record(&there);
    let mut empty = hint(Some(&mine));
    empty.payload = None;
    open.say.send(empty).await.expect("said");
    let rejected = Some(hint_ack::Outcome::Rejected);
    assert_eq!(open.next().await.expect("served"), rejected);

    let addr = listens(&there.svc.tenants(), None).await;
    let mut stream = TcpStream::connect(addr).await.expect("connected");
    for none in ["42", "[]", r#"{"file_id":1}"#] {
        let answer = said(&mut stream, none.as_bytes()).await.expect("an answer");
        assert!(answer.contains("no_type"), "{answer}");
    }
    let too_long = 65_537_u32.to_be_bytes();
    stream.write_all(&too_long).await.expect("sent");
    let _ = closed(stream).await;
    there.svc.tick();
    let of = Some(mine.handle.clone());
    let mut wanted = vec![
        (HERE, of, Outcome::Invalid, 1),
        (OTHER, None, Outcome::Invalid, 4),
    ];
    wanted.sort_by_key(|(whose, ..)| whose.0);
    assert_eq!(hints_on_record(&there), wanted);
}

/// A stream that asks about a workflow of another tenant leaves no count anywhere.
#[tokio::test]
async fn a_hint_for_somebody_elses_workflow_is_not_counted() {
    let mut there = There::new().await;
    let theirs = there.declare(OTHER).await;
    let _ = told(there.stream(HERE, None, &theirs).await.next().await);
    there.svc.tick();
    assert_eq!(hints_on_record(&there), vec![]);
}

/// What holds for everybody, and changes when the test says so. `None`: nobody can tell.
struct Holds(Mutex<Option<InForce>>);

impl Rules for Holds {
    fn of(&self, _: Option<OrgId>) -> Option<InForce> {
        *self.0.lock().expect("rules")
    }
}

impl Holds {
    fn new() -> (Arc<Self>, RulesSlot) {
        let holds = Arc::new(Self(Mutex::new(Some(InForce::default()))));
        let slot = RulesSlot::default();
        slot.set(Arc::clone(&holds) as _);
        (holds, slot)
    }

    fn change(&self, f: impl FnOnce(&mut InForce)) {
        f(self.0.lock().expect("rules").as_mut().expect("known"));
    }

    fn state(&self, state: OptOut) {
        self.change(|now| now.state = state);
    }
}

/// I-WA12, ADR-021 §14 D3. A stream that says nothing ends too, or it would keep its place for minutes.
#[tokio::test]
async fn a_stream_of_hints_ends_when_the_service_is_switched_off() {
    for says in [true, false] {
        let (holds, rules) = Holds::new();
        let mut there = There::under(rules, Limits::default()).await;
        let of = there.declare(HERE).await;
        let mut open = there.stream(HERE, None, &of).await;
        let accepted = Ok(Some(hint_ack::Outcome::Accepted));
        assert_eq!(open.next().await.map_err(|e| e.code()), accepted);
        holds.state(OptOut::Draining);
        open.say.send(hint(Some(&of))).await.expect("sent");
        let answer = open.next().await.map_err(|e| e.code());
        assert_eq!(answer, accepted, "it goes on");
        holds.state(OptOut::Disabled);
        if says {
            open.say.send(hint(Some(&of))).await.expect("sent");
        }
        assert_eq!(told(open.next().await).0, Code::FailedPrecondition);
        let mut again = there.stream(HERE, None, &of).await;
        assert_eq!(told(again.next().await).0, Code::FailedPrecondition);
        *holds.0.lock().expect("rules") = None;
        let mut again = there.stream(HERE, None, &of).await;
        let refused = told(again.next().await).0;
        assert_eq!(refused, Code::Unavailable, "nobody can tell");
    }
}

/// A hint over TCP names no workflow that could go on, so the stream ends in `draining` too.
#[tokio::test]
async fn a_tcp_stream_ends_when_the_service_is_being_switched_off() {
    for off in [Some(OptOut::Draining), Some(OptOut::Disabled), None] {
        let (holds, rules) = Holds::new();
        let addr = listens(&Tenants::new(Limits::default(), rules), None).await;
        let mut silent = TcpStream::connect(addr).await.expect("connected");
        let mut talks = TcpStream::connect(addr).await.expect("connected");
        let mut says_nothing = TcpStream::connect(addr).await.expect("connected");
        assert!(hinted(&mut says_nothing).await.is_some());
        assert!(hinted(&mut silent)
            .await
            .expect("an answer")
            .contains("true"));
        match off {
            Some(state) => holds.state(state),
            None => *holds.0.lock().expect("rules") = None,
        }
        let why = off.map_or("cannot tell", |_| "advisory disabled");
        if let Some(answer) = hinted(&mut talks).await {
            assert!(answer.contains(why), "{answer}");
        }
        assert_eq!(hinted(&mut talks).await, None);
        // Empty messages, and never a second without one.
        let ends = async {
            while says_nothing.write_all(&[0; 4]).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let ended = tokio::time::timeout(SOON, ends).await;
        ended.expect("empty messages keep it open");
        let mut nothing = [0; 1];
        let end = tokio::time::timeout(SOON, silent.read(&mut nothing)).await;
        assert!(matches!(end, Ok(Ok(0))), "{off:?}: {end:?}");
    }
}

/// I-WA7: bytes of declared prefetches, over both listeners.
#[tokio::test]
async fn prefetches_are_declared_up_to_the_budget() {
    let few = BudgetConfig {
        prefetch_bytes_per_sec: 1000,
        ..BudgetConfig::default()
    };
    let mut there = There::with(few, Limits::default()).await;
    let of = there.declare(HERE).await;
    let mut open = there.stream(HERE, None, &of).await;
    let accepted = Ok(Some(hint_ack::Outcome::Accepted));
    assert_eq!(open.next().await.map_err(|e| e.code()), accepted);
    let tuple = |length| PrefetchTuple {
        length,
        ..PrefetchTuple::default()
    };
    let mut reads = hint(Some(&of));
    reads.payload = Some(Payload::Prefetch(PrefetchHint {
        tuples: vec![tuple(600), tuple(401)],
        ..PrefetchHint::default()
    }));
    open.say.send(reads).await.expect("sent");
    let answers = open.answers.as_mut().expect("open");
    let answer = answers.message().await.expect("goes on").expect("one");
    let Some(Answer::HintAck(ack)) = answer.payload else {
        panic!("{answer:?}");
    };
    assert_eq!(ack.outcome(), hint_ack::Outcome::Throttled);
    let code = ack.error.expect("why").code;
    assert_eq!(code, i32::from(AdvisoryErrorCode::PrefetchBudgetExceeded));

    let tenants = Tenants::new(Limits::default(), RulesSlot::fixed(few));
    let addr = listens(&tenants, None).await;
    let mut on = TcpStream::connect(addr).await.expect("connected");
    for (what, is_taken) in [
        (
            r#"{"type":"prefetch","file_id":1,"offset":0,"length":1001}"#,
            false,
        ),
        (
            r#"{"type":"prefetch","tuples":[{"length":600},{"length":401}]}"#,
            false,
        ),
        (
            r#"{"type":"prefetch","file_id":1,"offset":0,"length":1000}"#,
            true,
        ),
    ] {
        let answer = said(&mut on, what.as_bytes()).await.expect("an answer");
        assert_eq!(answer.contains("true"), is_taken, "{what}: {answer}");
    }
}

// I-WA14: what hints may ask for.

const IN: NamespaceId = NamespaceId(uuid::Uuid::from_u128(1));
const HELD: NamespaceId = NamespaceId(uuid::Uuid::from_u128(2));

/// Whose the compositions 1 to 3 are, and where. 5 comes a little later. It cannot tell of 9, and
/// nobody hears of 7 before `goes_on`.
#[derive(Default)]
struct Named {
    looks: AtomicU32,
    is_halted: AtomicBool,
    goes_on: AtomicBool,
    hanging: AtomicU32,
}

/// Lets those that hang go on, also if the test fails: its runtime waits for them.
struct GoOn(Arc<Named>);

impl Drop for GoOn {
    fn drop(&mut self) {
        self.0.goes_on.store(true, Ordering::SeqCst);
    }
}

impl Named {
    fn slot() -> (Arc<Self>, CompositionsSlot) {
        let (named, slot) = (Arc::<Self>::default(), CompositionsSlot::default());
        let _ = slot.set(Arc::clone(&named) as _);
        (named, slot)
    }

    fn looks(&self) -> u32 {
        self.looks.load(Ordering::SeqCst)
    }
}

#[tonic::async_trait]
impl Compositions for Named {
    fn place_of(
        &self,
        of: kiseki_common::ids::CompositionId,
    ) -> Result<Option<(OrgId, NamespaceId)>, Unknown> {
        let looks = self.looks.fetch_add(1, Ordering::SeqCst);
        match of.0.as_u128() {
            1 => Ok(Some((HERE, IN))),
            5 if looks > 2 => Ok(Some((HERE, IN))),
            7 => {
                self.hanging.fetch_add(1, Ordering::SeqCst);
                while !self.goes_on.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(None)
            }
            2 => Ok(Some((HERE, HELD))),
            3 => Ok(Some((OTHER, HELD))),
            9 => Err(Unknown),
            _ => Ok(None),
        }
    }

    fn may_miss(&self) -> bool {
        self.is_halted.load(Ordering::SeqCst)
    }

    async fn a_moment(&self) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    async fn is_held(&self, _: OrgId, namespace: NamespaceId) -> bool {
        namespace == HELD
    }
}

fn asks(of: &WorkflowRef, body: impl Into<Option<pb::hint::Body>>) -> AdvisoryClientMessage {
    let body = body.into();
    let mut said = hint(Some(of));
    said.payload = Some(Payload::Hint(pb::Hint {
        hint_id: vec![3; 16],
        body,
    }));
    said
}

fn priority(asked: pb::Priority) -> pb::hint::Body {
    let priority = asked.into();
    pb::hint::Body::Priority(pb::PriorityHint { priority })
}

fn intent(asked: pb::RetentionIntent, of: &str) -> pb::hint::Body {
    let asked = pb::RetentionIntentHint {
        intent: asked.into(),
        composition: Some(CompositionId { value: of.into() }),
    };
    pb::hint::Body::RetentionIntent(asked)
}

fn temp(of: u128) -> pb::hint::Body {
    let of = uuid::Uuid::from_u128(of).to_string();
    intent(pb::RetentionIntent::Temp, &of)
}

impl Open {
    /// The answer to this one hint, with the text of the error if there is one.
    async fn asked(
        &mut self,
        what: AdvisoryClientMessage,
    ) -> Result<(hint_ack::Outcome, Option<(AdvisoryErrorCode, String)>), Status> {
        self.say.send(what).await.expect("said");
        let answers = self.answers.as_mut().expect("open");
        let answer = tokio::time::timeout(SOON, answers.message()).await;
        match answer.expect("in time")?.expect("an answer").payload {
            Some(Answer::HintAck(ack)) => {
                assert_eq!(ack.hint_id, vec![3; 16]);
                let error = ack.error.as_ref().map(|e| (e.code(), e.message.clone()));
                Ok((ack.outcome(), error))
            }
            other => panic!("{other:?}"),
        }
    }

    async fn code(&mut self, what: AdvisoryClientMessage) -> Result<(), AdvisoryErrorCode> {
        match self.asked(what).await.expect("served") {
            (hint_ack::Outcome::Accepted, None) => Ok(()),
            (hint_ack::Outcome::Rejected, Some((code, _))) => Err(code),
            other => panic!("{other:?}"),
        }
    }
}

async fn advance(there: &mut There, of: &WorkflowRef, to: u64) -> Result<(), AdvisoryErrorCode> {
    let asked = pb::PhaseAdvanceRequest {
        correlation: hint(Some(of)).correlation,
        next_phase_id: to,
        next_phase_tag: String::new(),
    };
    let answer = there.client.phase_advance(by(HERE, None, asked)).await;
    match answer.expect("answered").into_inner().outcome {
        Some(pb::phase_advance_response::Outcome::Error(e)) => Err(e.code()),
        _ => Ok(()),
    }
}

/// A phase keeps what held when it began, and the next one begins only if what this one asked for
/// is still allowed (I-WA18).
#[tokio::test]
async fn a_hint_asks_for_no_priority_above_the_highest() {
    use pb::Priority as Of;
    let (holds, rules) = Holds::new();
    let mut there = There::under(rules, Limits::default()).await;
    let mine = there.declare(HERE).await;
    let mut open = there.stream(HERE, None, &mine).await;
    assert!(open.next().await.expect("served").is_some());
    assert_eq!(
        open.code(asks(&mine, priority(Of::Interactive))).await,
        Ok(())
    );

    let highest = |to| holds.change(|now| now.bounds.priority = to);
    highest(Priority::Batch);
    let still = open.code(asks(&mine, priority(Of::Interactive))).await;
    assert_eq!(still, Ok(()), "of the phase that began before");
    let revoked = Err(AdvisoryErrorCode::PriorityRevoked);
    assert_eq!(advance(&mut there, &mine, 2).await, revoked);
    highest(Priority::Interactive);
    assert_eq!(advance(&mut there, &mine, 2).await, Ok(()));
    // This phase has asked for nothing yet.
    highest(Priority::Batch);
    assert_eq!(advance(&mut there, &mine, 3).await, Ok(()));

    let before = there.records(HERE).len();
    let refused = open.asked(asks(&mine, priority(Of::Interactive))).await;
    let (outcome, error) = refused.expect("served");
    assert_eq!(outcome, hint_ack::Outcome::Rejected);
    assert_eq!(error.expect("why").0, AdvisoryErrorCode::PriorityNotAllowed);
    let recorded = there.records(HERE);
    assert_eq!(recorded.len(), before + 1);
    let last = recorded.last().expect("one");
    assert_eq!(last, "hint-rejected:  reason=priority not allowed");
    // What was refused does not count as asked for.
    for (to, phase) in [(Of::Batch, 4), (Of::Bulk, 5)] {
        assert_eq!(open.code(asks(&mine, priority(to))).await, Ok(()));
        assert_eq!(advance(&mut there, &mine, phase).await, Ok(()));
    }
    // The highest of a phase counts, not the last.
    for to in [Of::Batch, Of::Bulk] {
        assert_eq!(open.code(asks(&mine, priority(to))).await, Ok(()));
    }
    highest(Priority::Bulk);
    assert_eq!(advance(&mut there, &mine, 6).await, revoked);

    // One that says nothing that is known is no hint, and nobody is told more than that.
    for unknown in [Some(priority(Of::Unspecified)), None] {
        let answer = open.asked(asks(&mine, unknown)).await.expect("served");
        assert_eq!(answer, (hint_ack::Outcome::Rejected, None));
    }
}

#[tokio::test]
async fn a_workflow_has_a_profile_that_the_tenant_allows() {
    let (holds, rules) = Holds::new();
    let mut there = There::under(rules, Limits::default()).await;
    let only = |all: &[WorkloadProfile]| {
        let all: Profiles = all.iter().copied().collect();
        holds.change(|now| now.bounds.profiles = all);
    };
    let mine = there.declare(HERE).await;
    only(&[WorkloadProfile::BatchEtl]);
    let revoked = Err(AdvisoryErrorCode::ProfileRevoked);
    assert_eq!(advance(&mut there, &mine, 2).await, revoked);

    let declare = |there: &There, profile: pb::WorkloadProfile| {
        let mut client = there.client.clone();
        async move {
            let asked = DeclareWorkflowRequest {
                client_id: None,
                profile: profile.into(),
                initial_phase_id: 1,
                initial_phase_tag: String::new(),
                ttl_seconds: 0,
            };
            let answer = client.declare_workflow(by(HERE, None, asked)).await?;
            Ok::<_, Status>(match answer.into_inner().outcome {
                Some(declare_workflow_response::Outcome::Error(e)) => Err(e.code()),
                _ => Ok(()),
            })
        }
    };
    let before = there.records(HERE).len();
    let refused = declare(&there, pb::WorkloadProfile::AiTraining).await;
    let not_allowed = AdvisoryErrorCode::ProfileNotAllowed;
    assert_eq!(refused.expect("answered"), Err(not_allowed));
    let recorded = there.records(HERE);
    assert_eq!(recorded.len(), before + 1);
    let last = recorded.last().expect("one");
    assert!(last.starts_with("declare-workflow-rejected: "), "{last}");
    assert_eq!(there.svc.active_workflows(), 1);
    let taken = declare(&there, pb::WorkloadProfile::BatchEtl).await;
    assert_eq!(taken.expect("answered"), Ok(()));

    // Refused ones do not fill the audit log, and keep nobody else out.
    let mut busy = 0;
    for _ in 0..40 {
        match declare(&there, pb::WorkloadProfile::AiTraining).await {
            Ok(refused) => assert_eq!(refused, Err(not_allowed)),
            Err(status) => {
                assert_eq!(status.code(), Code::ResourceExhausted);
                busy += 1;
            }
        }
    }
    assert!(busy > 20, "{busy}");
    let taken = declare(&there, pb::WorkloadProfile::BatchEtl).await;
    assert_eq!(taken.expect("answered"), Ok(()));

    only(&[WorkloadProfile::AiTraining, WorkloadProfile::BatchEtl]);
    assert_eq!(advance(&mut there, &mine, 2).await, Ok(()));
}

/// I-WA14, I-WA6: what a hold covers does not go early, and another tenant's is as none.
#[tokio::test]
async fn what_is_held_does_not_go_early() {
    let named = CompositionsSlot::default();
    let rules = RulesSlot::fixed(budget(100));
    let mut there = There::knowing(Arc::clone(&named), rules, Limits::default()).await;
    let mine = there.declare(HERE).await;
    let mut early = there.stream(HERE, None, &mine).await;
    assert!(early.next().await.expect("served").is_some());
    let end = early.asked(asks(&mine, temp(1))).await.expect_err("knows");
    assert_eq!(
        end.code(),
        Code::Unavailable,
        "the gateway is not there yet"
    );
    let _ = named.set(Arc::<Named>::default());

    let mut open = there.stream(HERE, None, &mine).await;
    assert!(open.next().await.expect("served").is_some());
    there.svc.tick();
    let _ = hints_on_record(&there);
    let conflict = Err(AdvisoryErrorCode::RetentionPolicyConflict);
    assert_eq!(open.code(asks(&mine, temp(1))).await, Ok(()));
    assert_eq!(open.code(asks(&mine, temp(2))).await, conflict);
    let held = uuid::Uuid::from_u128(2).to_string();
    for kept in [pb::RetentionIntent::Working, pb::RetentionIntent::Final] {
        assert_eq!(open.code(asks(&mine, intent(kept, &held))).await, Ok(()));
    }
    let mut unknown = Vec::new();
    for of in [3, 4] {
        unknown.push(open.asked(asks(&mine, temp(of))).await.expect("served"));
    }
    assert_eq!(unknown[0], unknown[1]);
    let code = unknown[0].1.as_ref().expect("why").0;
    assert_eq!(code, AdvisoryErrorCode::ScopeNotFound);
    let nothing = intent(pb::RetentionIntent::Unspecified, &held);
    for no_hint in [nothing, intent(pb::RetentionIntent::Temp, "two")] {
        let answer = open.asked(asks(&mine, no_hint)).await.expect("served");
        assert_eq!(answer, (hint_ack::Outcome::Rejected, None));
    }
    there.svc.tick();
    let of = Some(mine.handle.clone());
    let expected = vec![
        (HERE, of.clone(), Outcome::Done, 3),
        (HERE, of, Outcome::Invalid, 5),
    ];
    assert_eq!(hints_on_record(&there), expected);
    let refused = there.records(HERE).into_iter();
    let refused: Vec<_> = refused
        .filter(|text| text.contains("hint-rejected: "))
        .collect();
    assert_eq!(refused.len(), 3, "{refused:?}");
    // Nor does the audit log tell them apart.
    assert_eq!(refused[1], refused[2]);
    assert!(refused[1].starts_with("scope-violation: "), "{refused:?}");

    let end = open.asked(asks(&mine, temp(9))).await.expect_err("knows");
    assert_eq!(end.code(), Code::Unavailable);
    // The tenant's budget has paid for it, so it is counted.
    there.svc.tick();
    let of = Some(mine.handle.clone());
    let throttled = vec![(HERE, of, Outcome::Unavailable, 1)];
    assert_eq!(hints_on_record(&there), throttled);
}

/// The time an answer takes does not tell another tenant's composition from none (I-WA6), and one
/// that this node does not have yet is waited for.
#[tokio::test]
async fn a_composition_is_waited_for() {
    let (named, slot) = Named::slot();
    let rules = RulesSlot::fixed(budget(100));
    let mut there = There::knowing(slot, rules, Limits::default()).await;
    let mine = there.declare(HERE).await;
    let mut open = there.stream(HERE, None, &mine).await;
    assert!(open.next().await.expect("served").is_some());

    assert_eq!(open.code(asks(&mine, temp(5))).await, Ok(()));
    assert!(named.looks() > 3);
    for unknown in [3, 4] {
        let asked = std::time::Instant::now();
        let answer = open.code(asks(&mine, temp(unknown))).await;
        assert_eq!(answer, Err(AdvisoryErrorCode::ScopeNotFound));
        let took = asked.elapsed();
        assert!(took >= Duration::from_millis(1050), "{took:?}");
    }

    // What is missing now may be there: this node's log is not read on.
    named.is_halted.store(true, Ordering::SeqCst);
    assert_eq!(open.code(asks(&mine, temp(1))).await, Ok(()));
    let end = open.asked(asks(&mine, temp(4))).await.expect_err("knows");
    assert_eq!(end.code(), Code::Unavailable);
}

/// The budget pays before anybody looks.
#[tokio::test]
async fn no_budget_no_look() {
    let (named, slot) = Named::slot();
    let mut there = There::knowing(slot, RulesSlot::fixed(budget(3)), Limits::default()).await;
    let mine = there.declare(HERE).await;
    let mut open = there.stream(HERE, None, &mine).await;
    assert!(open.next().await.expect("served").is_some());
    let mut taken = 0;
    for _ in 0..20 {
        let (outcome, _) = open.asked(asks(&mine, temp(1))).await.expect("served");
        taken += u32::from(outcome == hint_ack::Outcome::Accepted);
    }
    assert!(taken < 20);
    assert_eq!(named.looks(), taken);

    // Also for what is no hint.
    let mut throttled = 0;
    for _ in 0..20 {
        let (outcome, _) = open.asked(asks(&mine, None)).await.expect("served");
        throttled += u32::from(outcome == hint_ack::Outcome::Throttled);
    }
    assert!(throttled > 0);
}

/// A disk that hangs holds up the one who asked, and neither the others nor the end of the node.
#[tokio::test]
async fn a_look_that_hangs_holds_up_nobody_else() {
    let (named, slot) = Named::slot();
    let _go_on = GoOn(Arc::clone(&named));
    let rules = RulesSlot::fixed(budget(100));
    let mut there = There::knowing(slot, rules, Limits::default()).await;
    let mine = there.declare(HERE).await;
    let mut hang = Vec::new();
    for _ in 0..8 {
        let mut open = there.stream(HERE, None, &mine).await;
        assert!(open.next().await.expect("served").is_some());
        open.say.send(asks(&mine, temp(7))).await.expect("said");
        hang.push(open);
    }
    let theirs = there.declare(OTHER).await;
    let mut other = there.stream(OTHER, None, &theirs).await;
    assert!(other.next().await.expect("served").is_some());
    let unknown = other.code(asks(&theirs, temp(1))).await;
    assert_eq!(unknown, Err(AdvisoryErrorCode::ScopeNotFound));
    assert_eq!(named.hanging.load(Ordering::SeqCst), 4);
    let ours = hang.first_mut().expect("one").next();
    let end = tokio::time::timeout(Duration::from_secs(7), ours).await;
    let end = end.expect("the node does not wait for ever");
    assert_eq!(end.expect_err("knows").code(), Code::Unavailable);

    // Another one hangs, and the node stops all the same.
    other.say.send(asks(&theirs, temp(7))).await.expect("said");
    let hangs = async {
        while named.hanging.load(Ordering::SeqCst) < 5 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(SOON, hangs).await.expect("in time");
    there.svc.stop();
    let end = tokio::time::timeout(Duration::from_secs(2), other.next()).await;
    let end = end.expect("in time").expect_err("ends");
    assert!(end.message().contains("stop"), "{end}");
}

/// One that is too large takes from the same limit as others that are refused.
#[tokio::test]
async fn too_large_ones_are_refused_ones() {
    let (holds, rules) = Holds::new();
    holds.change(|now| now.bounds.priority = Priority::Bulk);
    let mut there = There::under(rules, Limits::default()).await;
    let mine = there.declare(HERE).await;
    let mut open = there.stream(HERE, None, &mine).await;
    assert!(open.next().await.expect("served").is_some());
    let mut said = asks(&mine, priority(pb::Priority::Batch));
    if let Some(Payload::Hint(hint)) = &mut said.payload {
        hint.hint_id = vec![3; 17];
    }
    for _ in 0..40 {
        open.asked(said.clone()).await.expect("served");
    }
    let what = asks(&mine, priority(pb::Priority::Batch));
    let answer = open.asked(what).await.expect("served");
    assert_eq!(answer, (hint_ack::Outcome::Throttled, None));
}

/// A workflow that is to end does so, whatever else has changed for it.
#[tokio::test]
async fn draining_comes_before_the_bounds() {
    let (holds, rules) = Holds::new();
    let mut there = There::under(rules, Limits::default()).await;
    let mine = there.declare(HERE).await;
    let only: Profiles = [WorkloadProfile::BatchEtl].into_iter().collect();
    holds.change(|now| now.bounds.profiles = only);
    holds.state(OptOut::Draining);
    let disabled = Err(AdvisoryErrorCode::AdvisoryDisabled);
    assert_eq!(advance(&mut there, &mine, 2).await, disabled);
    assert_eq!(there.svc.active_workflows(), 0);
}

/// What was allowed when a call came may not be when its turn comes.
#[tokio::test]
async fn a_declaration_is_judged_when_its_turn_comes() {
    let (holds, rules) = Holds::new();
    let mut there = There::under(rules, Limits::default()).await;
    let _ = there.declare(HERE).await;
    let turn = there.svc.tenants().turn(Some(HERE));
    let turn = turn.lock().await;
    let mut client = there.client.clone();
    let asked = DeclareWorkflowRequest {
        client_id: None,
        profile: 1,
        initial_phase_id: 1,
        initial_phase_tag: String::new(),
        ttl_seconds: 0,
    };
    let waits = tokio::spawn(async move { client.declare_workflow(by(HERE, None, asked)).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let only: Profiles = [WorkloadProfile::BatchEtl].into_iter().collect();
    holds.change(|now| now.bounds.profiles = only);
    drop(turn);
    let answer = waits.await.expect("ran").expect("answered").into_inner();
    let Some(declare_workflow_response::Outcome::Error(why)) = answer.outcome else {
        panic!("declared with a profile that is not allowed")
    };
    assert_eq!(why.code(), AdvisoryErrorCode::ProfileNotAllowed);
}

/// Refused hints do not fill the audit log, nor do they use up what the tenant's calls need.
#[tokio::test]
async fn refused_hints_have_a_limit_of_their_own() {
    let (holds, rules) = Holds::new();
    holds.change(|now| now.bounds.priority = Priority::Bulk);
    let mut there = There::under(rules, Limits::default()).await;
    let mine = there.declare(HERE).await;
    let mut open = there.stream(HERE, None, &mine).await;
    assert!(open.next().await.expect("served").is_some());
    let mut quiet = 0;
    for _ in 0..60 {
        let what = asks(&mine, priority(pb::Priority::Batch));
        match open.asked(what).await.expect("served") {
            (hint_ack::Outcome::Rejected, Some(_)) => {}
            (hint_ack::Outcome::Throttled, None) => quiet += 1,
            other => panic!("{other:?}"),
        }
    }
    let recorded = there.records(HERE).into_iter();
    let recorded = recorded.filter(|text| text.starts_with("hint-rejected: "));
    assert_eq!(recorded.count(), 60 - quiet);
    assert!(quiet > 30, "{quiet}");
    let _ = there.declare(HERE).await;
}

/// What is judged with a record is asked for over gRPC only.
#[tokio::test]
async fn the_tcp_stream_has_the_same_bounds() {
    let (holds, rules) = Holds::new();
    let tenants = Tenants::new(Limits::default(), rules);
    let addr = listens(&tenants, None).await;
    let mut here = TcpStream::connect(addr).await.expect("connected");
    holds.change(|now| {
        now.bounds.profiles = [WorkloadProfile::AiTraining].into_iter().collect();
    });
    for (what, is_taken) in [
        (r#"{"type":"profile","profile":"ai-training"}"#, true),
        (r#"{"type":"profile","profile":"ai_training"}"#, true),
        (r#"{"type":"profile","profile":"default"}"#, true),
        (r#"{"type":"profile","profile":"batch-etl"}"#, false),
        (r#"{"type":"profile","profile":"mine"}"#, false),
        (r#"{"type":"profile"}"#, false),
        (r#"{"type":"priority","priority":"bulk"}"#, false),
        (r#"{"type":"retention_intent","intent":"temp"}"#, false),
    ] {
        let answer = said(&mut here, what.as_bytes()).await.expect("an answer");
        assert_eq!(answer.contains("true"), is_taken, "{what}: {answer}");
        assert!(!answer.contains("mine"), "{answer}");
    }
}
