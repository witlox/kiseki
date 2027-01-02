use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use kiseki_audit::operations::group::{Ask, Reply};
use kiseki_audit::operations::ledger::{PipelineOf, Told};
use kiseki_audit::operations::recorder::{Ended, Need, Request};
use kiseki_audit::operations::ship::NotTaken;
use kiseki_audit::operations::{Operation, Outcome, Surface, Who};
use kiseki_audit::raft::OpenRaftAuditStore;
use kiseki_common::cluster_nodes::ClusterNodes;
use kiseki_common::ids::NodeId;
use kiseki_control::operation_records::RecordsKeeper as _;
use kiseki_gateway::tenant_key_cache::TenantKeyFetcher;
use tonic::Code;
use uuid::Uuid;

use super::super::room::Disks;
use super::super::running::Running;
use super::super::segments::{tests::gateway, Segments};
use super::super::ToTheLeader;
use super::*;
use crate::audit_forward::GrpcForwardTransport;
use part::Part as Sent;

const TENANT: OrgId = OrgId(Uuid::from_u128(7));
const OTHER: OrgId = OrgId(Uuid::from_u128(8));

fn material(tenant: OrgId) -> TenantKeyMaterial {
    let root = tenant.0.as_bytes()[15];
    TenantKeyMaterial::new(BTreeMap::from([(1, [1; 32])]), [root; 32]).unwrap()
}

/// A keyserver: what it answers in place of keys, if anything.
#[derive(Default)]
struct Keyserver(Mutex<Option<DeltaCodecError>>);

#[tonic::async_trait]
impl TenantKeyFetcher for Keyserver {
    async fn fetch(&self, tenant: OrgId) -> Result<TenantKeyMaterial, DeltaCodecError> {
        let answer = *self.0.lock().unwrap();
        answer.map_or_else(|| Ok(material(tenant)), Err)
    }
}

fn cache(answer: Option<DeltaCodecError>) -> Arc<TenantKeyCache> {
    let from = Arc::new(Keyserver(Mutex::new(answer)));
    let ttl = Duration::from_secs(60);
    Arc::new(TenantKeyCache::new(from, Arc::new(|| None), ttl))
}

async fn parts(reader: &dyn RecordsReader, tenant: OrgId) -> Result<Vec<Sent>, Status> {
    let mut answer = reader.read(tenant, 0, u64::MAX).await?;
    let mut all = Vec::new();
    while let Some(part) = answer.next().await {
        all.push(part?.part.unwrap());
    }
    Ok(all)
}

fn records(parts: Vec<Sent>) -> Vec<pb::OperationRecord> {
    let of = |part| match part {
        Sent::Records(records) => records.records,
        _ => Vec::new(),
    };
    parts.into_iter().flat_map(of).collect()
}

async fn happens(way: &ToTheLeader, of: OrgId) {
    let id = Some(*of.0.as_bytes());
    let taken = way
        .group
        .append_event("KeyRotation", "admin", id, "rotated");
    taken.await.unwrap();
}

/// And the events of the tenant's own stream before it, if it takes them, and after each what it may confirm.
async fn a_receiver_gets_the_same(
    there: &dyn RecordsReader,
    way: ToTheLeader,
    found: &[pb::OperationRecord],
) {
    for of in [TENANT, OTHER, TENANT] {
        happens(&way, of).await;
    }
    let refused = there
        .fetch(TENANT, true)
        .await
        .unwrap()
        .next()
        .await
        .unwrap();
    assert_eq!(refused.unwrap_err().code(), Code::FailedPrecondition);
    let keeping = super::super::keeping::Keeping(way.clone());
    keeping.set_pipeline(TENANT, true).await.unwrap();
    // The place of the first one is free when its task has ended.
    let mut answer = loop {
        match there.fetch(TENANT, true).await {
            Ok(answer) => break answer,
            Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    };
    let mut fetched = Vec::new();
    while let Some(part) = answer.next().await {
        fetched.push(part.unwrap().part.unwrap());
    }
    let Some(Sent::Fetched(up_to)) = fetched.last().cloned() else {
        panic!("{fetched:?}");
    };
    let Sent::Events(head) = &fetched[0] else {
        panic!("{fetched:?}");
    };
    assert_eq!((head.confirmed, head.first), (0, 1));
    let Sent::Told(told) = &fetched[1] else {
        panic!("{fetched:?}");
    };
    let told: Vec<_> = told.events.iter().collect();
    let texts = told
        .iter()
        .map(|e| (e.sequence, &*e.r#type, &*e.actor, &*e.text));
    let wanted = [1, 2].map(|n| (n, "KeyRotation", "admin", "rotated"));
    assert_eq!(texts.collect::<Vec<_>>(), wanted);
    assert!(told[0].at_ms > 0);
    let Sent::EventsFetched(events) = fetched[2] else {
        panic!("{fetched:?}");
    };
    assert_eq!(records(fetched), found);
    let confirm = |events| keeping.confirm(TENANT, vec![up_to], events, "CN=r".to_owned());
    let old = pb::EventsFetched {
        pipeline: 0,
        ..events
    };
    assert_eq!(confirm(Some(old)).await.unwrap(), (vec![1], false));
    assert_eq!(keeping.pipeline(TENANT).await.unwrap().events_confirmed, 0);
    assert_eq!(confirm(Some(events)).await.unwrap(), (vec![1], true));
    let alone = keeping.confirm(TENANT, vec![], Some(events), "CN=r".to_owned());
    assert_eq!(alone.await.unwrap(), (vec![], true));
    let now = keeping.pipeline(TENANT).await.unwrap();
    assert_eq!((now.events_confirmed, now.events_last), (2, 2));
    let confirmed = (now.nodes[0].confirmed_ms, &*now.last_by);
    assert_eq!(confirmed, (up_to.to_ms, "CN=r"));
    assert!(now.last_ms > 0);
}

/// Events have nothing that a key opens. Whoever does not ask for them gets none.
async fn events_need_no_key(away: &dyn RecordsReader) {
    for (with_events, wanted) in [(true, 3), (false, 0)] {
        let mut answer = away.fetch(TENANT, with_events).await.unwrap();
        let mut events = 0;
        while let Some(Ok(part)) = answer.next().await {
            events += usize::from(matches!(
                part.part.unwrap(),
                Sent::Events(_) | Sent::Told(_) | Sent::EventsFetched(_)
            ));
        }
        assert_eq!(events, wanted);
    }
}

/// From a request to what the tenant's admin reads. After the shred the records are there, and
/// who it was is not.
#[tokio::test]
async fn a_tenants_admin_reads_who_did_what() {
    let dir = tempfile::tempdir().unwrap();
    let alone = BTreeMap::new();
    let group = OpenRaftAuditStore::new(1, &alone, None);
    let group = Arc::new(group.await.unwrap());
    let others = GrpcForwardTransport::plaintext(ClusterNodes::default(), "node-1".to_owned());
    let way = ToTheLeader {
        group,
        node: 1,
        others: Arc::new(others.unwrap()),
    };
    let gateway = gateway();
    let chunks = kiseki_chunk::arc_async(kiseki_chunk::ChunkStore::new());
    let disks = Disks::new(chunks, dir.path(), 1 << 40, 300, false);
    let node = Running::start(
        dir.path(),
        way.clone(),
        &gateway,
        Duration::ZERO,
        None,
        (disks, None),
    )
    .unwrap();
    let sealed = |tenant| {
        let who = serde_json::json!(["https://idp", "ann"]).to_string();
        let sealed = material(tenant).seal_identity(tenant, who.as_bytes());
        Arc::from(sealed.unwrap())
    };
    for (tenant, identity) in [
        (TENANT, Some(sealed(TENANT))),
        (OTHER, Some(sealed(OTHER))),
        (TENANT, None),
        (TENANT, Some(Arc::from(NO_KEY))),
        // Nobody can have put it there but a node, and it is not this tenant's.
        (TENANT, Some(sealed(OTHER))),
    ] {
        let request = Request {
            surface: Surface::S3,
            operation: Operation::SetAttributes,
            tenant,
            who: Who {
                principal: Arc::from("somebody"),
                identity,
            },
            workflow: Some(Uuid::from_u128(3)),
            token: Some(4),
        };
        let within = Duration::from_secs(10);
        let place = node.recorder().place(request, Need::Deferred, within).await;
        place.unwrap().fill(Ended::with(Outcome::NotPermitted));
    }
    node.stop().await;

    let reading = |answer| Reading {
        way: Asked(way.clone()),
        segments: Arc::new(Segments::new(Arc::clone(&gateway), Duration::ZERO)),
        keys: cache(answer),
        readers: Readers::default(),
    };
    let there = reading(None);
    let all = parts(&there, TENANT).await.unwrap();
    assert!(matches!(&all[0], Sent::Node(n) if n.node_id == 1 && n.gaps.is_empty()));
    let ann = Some(Identity {
        issuer: "https://idp".into(),
        subject: "ann".into(),
    });
    let of = |records: &[pb::OperationRecord]| -> Vec<_> {
        let who = records.iter();
        who.map(|r| (r.identity.clone(), r.identity_sealed))
            .collect()
    };
    let found = records(all);
    let wanted = [
        (ann.clone(), false),
        (None, false),
        (None, true),
        (None, true),
    ];
    assert_eq!(of(&found), wanted);
    let first = &found[0];
    assert_eq!(
        (&*first.surface, &*first.operation, &*first.outcome),
        ("s3", "set-attributes", "not-permitted")
    );
    assert_eq!(first.principal, "somebody");
    assert_eq!(first.workflow_ref, Uuid::from_u128(3).to_string());
    assert_eq!(first.fencing_token, Some(4));
    a_receiver_gets_the_same(&there, way.clone(), &found).await;
    // I-A2: the other tenant's are the other tenant's.
    let other = records(parts(&there, OTHER).await.unwrap());
    assert_eq!(of(&other), [(ann, false)]);

    let shredded = reading(Some(DeltaCodecError::TenantShredded));
    let found = records(parts(&shredded, TENANT).await.unwrap());
    let sealed = [(None, true), (None, false), (None, true), (None, true)];
    assert_eq!(of(&found), sealed);
    // Keys that are away may come back: nobody is told that the names are gone.
    let away = reading(Some(DeltaCodecError::KeyUnavailable));
    let refused = parts(&away, TENANT).await.unwrap_err();
    assert_eq!(refused.code(), Code::Unavailable);
    happens(&way, TENANT).await;
    events_need_no_key(&away).await;
}

#[derive(Clone)]
struct Nobody;

impl Link for Nobody {
    async fn ask(&self, _: Ask) -> Result<Reply, NotTaken> {
        Err(NotTaken("away".into()))
    }
}

/// An answer that stops in the middle does not look like one that is complete.
#[tokio::test]
async fn an_answer_that_is_cut_off_ends_with_an_error() {
    let reading = Reading {
        way: Asked(Nobody),
        segments: Arc::new(Segments::new(gateway(), Duration::ZERO)),
        keys: cache(None),
        readers: Readers::default(),
    };
    let refused = parts(&reading, TENANT).await.unwrap_err();
    assert_eq!(refused.code(), Code::Unavailable);
    assert!(refused.message().contains("away"));
}

/// Ten nodes, each with a request of ann that was begun.
#[derive(Clone)]
struct TenNodes;

impl Link for TenNodes {
    async fn ask(&self, ask: Ask) -> Result<Reply, NotTaken> {
        let tenant = match ask {
            Ask::Of(tenant) => tenant,
            Ask::Pipeline(_) => {
                let on = PipelineOf {
                    on: true,
                    ..PipelineOf::default()
                };
                return Ok(Reply::Pipeline(on));
            }
            other => panic!("{other:?}"),
        };
        let who = serde_json::json!(["https://idp", "ann"]).to_string();
        let sealed = material(tenant).seal_identity(tenant, who.as_bytes());
        let begun = Record {
            sequence: 1,
            at_ms: 5,
            surface: Surface::S3,
            operation: Operation::Write,
            outcome: Outcome::Begun,
            begun: None,
            tenant,
            who: Who {
                principal: Arc::from("somebody"),
                identity: Some(Arc::from(sealed.unwrap())),
            },
            namespace: None,
            object: None,
            workflow: None,
            token: None,
            bytes: 0,
        };
        let told = (1..=10).map(|node| Told {
            node: NodeId(node),
            complete_to_ms: 10,
            segments: Vec::new(),
            begun: vec![begun.clone()],
            lost: Vec::new(),
            missing_ms: Vec::new(),
            horizon_ms: 0,
            confirmed_ms: 0,
            late: 0,
            given_up: Vec::new(),
        });
        Ok(Reply::Of(told.collect()))
    }
}

/// The least that the cache takes.
const FIVE_SECONDS: Duration = Duration::from_secs(5);

/// With the keyserver that it asks every five seconds.
fn over<L: Link + Clone>(way: L) -> (Reading<L, impl Objects>, Arc<Keyserver>) {
    let keyserver = Arc::new(Keyserver::default());
    let keys = TenantKeyCache::new(Arc::clone(&keyserver) as _, Arc::new(|| None), FIVE_SECONDS);
    let reading = Reading {
        way: Asked(way),
        segments: Arc::new(Segments::new(gateway(), Duration::ZERO)),
        keys: Arc::new(keys),
        readers: Readers::default(),
    };
    (reading, keyserver)
}

/// `I-K15`: who began to read before the shred does not go on to see who it was.
#[tokio::test(start_paused = true)]
async fn a_shred_counts_in_the_middle_of_an_answer() {
    let (reading, keyserver) = over(TenNodes);
    let mut answer = reading.read(TENANT, 0, u64::MAX).await.unwrap();
    let first = answer.next().await.unwrap().unwrap().part.unwrap();
    assert!(matches!(first, Sent::Node(_)));
    *keyserver.0.lock().unwrap() = Some(DeltaCodecError::TenantShredded);
    tokio::time::sleep(FIVE_SECONDS + Duration::from_secs(1)).await;
    let mut rest = Vec::new();
    while let Some(part) = answer.next().await {
        rest.push(part.unwrap().part.unwrap());
    }
    let rest = records(rest);
    assert_eq!(rest.len(), 10);
    let last = rest.last().unwrap();
    assert!(last.identity_sealed && last.identity.is_none());
}

/// Nobody can fill a node's memory with answers that they do not take.
#[tokio::test(start_paused = true)]
async fn so_many_read_at_a_time() {
    let (reading, _) = over(TenNodes);
    let begin = |n| reading.read(OrgId(Uuid::from_u128(n)), 0, u64::MAX);
    let mut first = begin(1).await.unwrap();
    let code = |refused: Result<Parts, Status>| refused.err().map(|status| status.code());
    let full = Some(Code::ResourceExhausted);
    assert_eq!(code(begin(1).await), full);
    let mut others = Vec::new();
    for n in 2..=4 {
        others.push(begin(n).await.unwrap());
    }
    assert_eq!(code(begin(5).await), full);
    // Who has gone gives their place to others.
    others.pop();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let fifth = begin(5).await.unwrap();
    assert_eq!(fifth.collect::<Vec<_>>().await.len(), 20);
    // And so does who takes nothing for a minute.
    tokio::time::sleep(Duration::from_secs(61)).await;
    drop(begin(1).await.unwrap());
    let mut last = None;
    while let Some(part) = first.next().await {
        last = Some(part);
    }
    assert_eq!(last.unwrap().unwrap_err().code(), Code::DeadlineExceeded);
}

/// They come back every minute: they and the admins do not keep each other out.
#[tokio::test(start_paused = true)]
async fn receivers_have_places_of_their_own() {
    let (reading, _) = over(TenNodes);
    let tenant = |n| OrgId(Uuid::from_u128(n));
    let mut admins = Vec::new();
    for n in 1..=4 {
        admins.push(reading.read(tenant(n), 0, u64::MAX).await.unwrap());
    }
    let fetch = |n| reading.fetch(tenant(n), false);
    let first = fetch(1).await.unwrap();
    let full = |refused: Result<Parts, Status>| refused.err().unwrap().code();
    assert_eq!(full(fetch(1).await), Code::ResourceExhausted);
    let second = fetch(2).await.unwrap();
    assert_eq!(full(fetch(3).await), Code::ResourceExhausted);

    // Whoever had one lets those go first who were refused.
    drop((first, second));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(full(fetch(1).await), Code::ResourceExhausted);
    assert_eq!(full(fetch(2).await), Code::ResourceExhausted);
    let third = fetch(3).await.unwrap();
    // And then nobody waits any more.
    drop(fetch(1).await.unwrap());
    drop(third);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(fetch(1).await.is_ok() && fetch(3).await.is_ok());
}

/// Two that ask again at once do not take every place before the third is back.
#[tokio::test(start_paused = true)]
async fn who_was_refused_has_the_next_place_a_minute_later() {
    let (reading, _) = over(TenNodes);
    let fetch = |n| reading.fetch(OrgId(Uuid::from_u128(n)), false);
    let sleep = |s| tokio::time::sleep(Duration::from_secs(s));
    let first = fetch(1).await.unwrap();
    let _second = fetch(2).await.unwrap();
    assert!(fetch(3).await.is_err());
    sleep(5).await;
    drop(first);
    sleep(57).await;
    assert!(fetch(1).await.is_err());
    sleep(1).await;
    assert!(fetch(3).await.is_ok());
}

#[derive(Clone)]
struct Broken;

impl Link for Broken {
    async fn ask(&self, _: Ask) -> Result<Reply, NotTaken> {
        panic!("as planned")
    }
}

#[tokio::test]
async fn an_answer_whose_reader_broke_off_ends_with_an_error() {
    let refused = parts(&over(Broken).0, TENANT).await.unwrap_err();
    assert_eq!(refused.code(), Code::Internal);
}

/// I-WA8: a record of hints says how many there were, and no other one says so.
#[test]
fn a_record_of_hints_says_how_many() {
    let of = |operation| Record {
        sequence: 1,
        at_ms: 5,
        surface: Surface::Advisory,
        operation,
        outcome: Outcome::Done,
        begun: None,
        tenant: OrgId(uuid::Uuid::from_u128(1)),
        who: Who {
            principal: Arc::from("-"),
            identity: None,
        },
        namespace: None,
        object: None,
        workflow: None,
        bytes: 41,
        token: None,
    };
    let told = |operation| {
        let told = super::record(&of(operation), None);
        (told.hints, told.bytes)
    };
    assert_eq!(told(Operation::Hint), (41, 0));
    assert_eq!(told(Operation::Write), (0, 41));
}
