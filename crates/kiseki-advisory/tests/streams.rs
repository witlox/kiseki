//! The streams of the advisory service over real connections (ADR-021 §12 D4 to D7): gRPC, and
//! the TCP listener with TLS.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kiseki_advisory::budget::BudgetConfig;
use kiseki_advisory::counting::{Counts, RecorderSlot};
use kiseki_advisory::grpc::{AdvisoryGrpc, Caller, CallerTenant, CallerUntil, MESSAGE_MAX};
use kiseki_advisory::stream::{run_advisory_stream_server, Tls};
use kiseki_advisory::tenants::{Limits, Tenants};
use kiseki_audit::operations::record::{Operation, Outcome, Surface};
use kiseki_audit::operations::recorder::Recorder;
use kiseki_audit::AuditOps as _;
use kiseki_common::ids::OrgId;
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

fn limits(hints_per_sec: u32) -> Limits {
    Limits::with(BudgetConfig {
        hints_per_sec,
        max_concurrent_workflows: 10,
        max_phases_per_workflow: 50,
    })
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
        Self::with(limits(100)).await
    }

    async fn with(limits: Limits) -> Self {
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
        let svc = AdvisoryGrpc::new(limits.budget.clone())
            .with_limits(limits)
            .with_counts(counts)
            .with_audit_slot(slot)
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
    let mut few = limits(100);
    few.streams = 2;
    let mut there = There::with(few).await;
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
    let mut there = There::new().await;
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
    let tenants = Tenants::new(limits(3));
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
        tenants.hint(Some(HERE), None, true).is_err(),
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
    let addr = listens(&Tenants::new(limits(100)), Some(tls)).await;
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
    let addr = listens(&Tenants::new(limits(100)), Some(tls)).await;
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
    let tenants = Tenants::new(limits(3));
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
    let mut few = limits(1000);
    few.streams = 2;
    let tenants = Tenants::new(few);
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
    let mut there = There::with(limits(5)).await;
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
        let svc = AdvisoryGrpc::new(limits(100).budget).with_counts(counts);
        for who in 0..900 {
            let who = Some(OrgId(uuid::Uuid::from_u128(who)));
            svc.tenants().hint(who, None, true).expect("taken");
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
