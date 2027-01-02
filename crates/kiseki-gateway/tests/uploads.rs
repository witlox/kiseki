//! An upload in parts goes on through every node (GH #716, ADR-040 §D11). The nodes ask each other
//! over gRPC, as servers do.
#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[path = "common/hydrate.rs"]
#[allow(dead_code)]
mod hydrate;
#[path = "common/limit.rs"]
mod limit;
#[path = "common/lists.rs"]
mod lists;

use lists::{anybody_does_everything, person, Cluster, Kept, NS, TENANT};

use kiseki_common::ids::{NamespaceId, NodeId, OrgId};
use kiseki_common::rights::{Requester, Source};
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::uploads::{Completes, OpenUpload, UploadsElsewhere as _};
use kiseki_gateway::mem_gateway::{InMemoryGateway, PartsElsewhere};
use kiseki_gateway::native::proxy_client::ProxyClient;
use kiseki_gateway::native::uploads_grpc::{AnswerUploads, AskUploads, ClusterNodes};
use kiseki_gateway::ops::{GatewayOps as _, ListedPart, ReadRequest, ReadSurface, Upload};
use kiseki_proto::v1::upload_service_server::UploadServiceServer;

/// The nodes that the cluster has.
#[derive(Default)]
struct Members(Mutex<Vec<u64>>);

#[async_trait::async_trait]
impl ClusterNodes for Members {
    async fn has(&self, node: NodeId) -> bool {
        self.0.lock().unwrap().contains(&node.0)
    }
}

/// Three nodes, each with a server for the others.
struct Three {
    cluster: Cluster,
    rights: Arc<Kept>,
    members: Arc<Members>,
    nodes: Vec<Arc<InMemoryGateway>>,
    asks: Vec<Arc<AskUploads>>,
    /// Without its runtime a server is gone with all its connections.
    servers: BTreeMap<u64, tokio::runtime::Runtime>,
    at: BTreeMap<u64, std::net::SocketAddr>,
}

impl Drop for Three {
    fn drop(&mut self) {
        for node in [1, 2, 3] {
            self.kill(node);
        }
    }
}

impl Three {
    fn new() -> Self {
        let mut three = Self {
            cluster: Cluster::new(),
            rights: Kept::stored(vec![anybody_does_everything()]),
            members: Arc::new(Members(Mutex::new(vec![1, 2, 3]))),
            nodes: Vec::new(),
            asks: Vec::new(),
            servers: BTreeMap::new(),
            at: BTreeMap::new(),
        };
        for node in [1, 2, 3] {
            let gw = three.gateway(node);
            three.nodes.push(gw);
            three.serve(node);
        }
        for (gw, node) in three.nodes.iter().zip(1..) {
            let proxy = ProxyClient::new().with_answer_timeout(Duration::from_secs(3));
            for (other, at) in three.at.iter().filter(|(other, _)| **other != node) {
                proxy.register_node(NodeId(*other), at.to_string());
            }
            let asks = AskUploads::new(Arc::new(proxy), Arc::clone(&three.members) as _);
            let asks = Arc::new(asks);
            gw.set_uploads_elsewhere(Arc::clone(&asks) as _);
            three.asks.push(asks);
        }
        three
    }

    fn gateway(&self, node: u64) -> Arc<InMemoryGateway> {
        Arc::new(self.cluster.live(&self.rights).with_node_id(node, 1))
    }

    /// The server of a node, at the address it had before.
    fn serve(&mut self, node: u64) {
        let at = self.at.get(&node).copied();
        let at = at.unwrap_or_else(|| ([127, 0, 0, 1], 0).into());
        let listener = std::net::TcpListener::bind(at).unwrap();
        listener.set_nonblocking(true).unwrap();
        self.at.insert(node, listener.local_addr().unwrap());
        let answers = UploadServiceServer::new(AnswerUploads::new(Arc::clone(self.node(node))));
        let mut runtime = tokio::runtime::Builder::new_multi_thread();
        let runtime = runtime.worker_threads(1).enable_all().build().unwrap();
        runtime.spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let arriving = tokio_stream::wrappers::TcpListenerStream::new(listener);
            let server = tonic::transport::Server::builder().add_service(answers);
            server.serve_with_incoming(arriving).await
        });
        self.servers.insert(node, runtime);
    }

    fn kill(&mut self, node: u64) {
        if let Some(server) = self.servers.remove(&node) {
            // Its port is free afterwards, and no connection to it is left.
            tokio::task::block_in_place(|| server.shutdown_timeout(Duration::from_secs(10)));
        }
    }

    fn node(&self, node: u64) -> &Arc<InMemoryGateway> {
        &self.nodes[usize::try_from(node).unwrap() - 1]
    }

    async fn begin(&self, node: u64, who: &Requester, name: &str) -> Upload {
        let begun = self.node(node).start_multipart(who, NS, name).await;
        begun.unwrap()
    }

    /// What `who` finds under `name` at that node.
    async fn content(&self, node: u64, who: &Requester, name: &str) -> Vec<u8> {
        let until = Instant::now() + Duration::from_secs(10);
        let gw = self.node(node);
        loop {
            if let Some(id) = gw.lookup_object_by_name(who, NS, name).await.unwrap() {
                let read = gw.read(ReadRequest {
                    who: who.clone(),
                    namespace_id: NS,
                    composition_id: id,
                    offset: 0,
                    length: 1 << 20,
                    surface: ReadSurface::Object,
                });
                return read.await.unwrap().data;
            }
            assert!(Instant::now() < until, "node {node} has no {name}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn listed(parts: &[(u32, &String)]) -> Vec<ListedPart> {
    let listed = parts.iter().map(|(number, etag)| ListedPart {
        number: *number,
        etag: (*etag).clone(),
    });
    listed.collect()
}

#[track_caller]
fn assert_none<T: std::fmt::Debug>(answer: &Result<T, GatewayError>, what: &str) {
    assert!(
        matches!(answer, Err(GatewayError::NotFound(_))),
        "{what}: {answer:?}"
    );
}

#[track_caller]
fn assert_not_now<T: std::fmt::Debug>(answer: &Result<T, GatewayError>, what: &str) {
    assert!(
        matches!(answer, Err(GatewayError::ServiceUnavailable(_))),
        "{what}: {answer:?}"
    );
}

/// `I-V5`: the node that was asked acknowledges the object. What it acknowledged before is older,
/// and what it or its client does next is newer, whatever the clock of the other node says.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_has_its_place_among_what_the_asked_node_acknowledges() {
    let three = Three::new();
    let anna = person("anna");
    let two = three.node(2);
    // Each of the two clocks is ahead once, by less than is refused.
    for (ahead, behind) in [(2, 1), (1, 2)] {
        let upload = three.begin(1, &anna, "x").await;
        two.upload_part(&upload, 1, b"uploaded").await.unwrap();
        let mut later = three.node(behind).perspective_now().unwrap();
        later.0.physical_ms += 1500;
        three.node(ahead).observe_perspective(later).unwrap();
        lists::write(two, &anna, "x", None).await.unwrap();
        let made = two.complete_parts(&upload, None, None).await.unwrap();
        // At once: who asks a node finds there what it has just told them.
        let found = two.lookup_object_by_name(&anna, NS, "x").await.unwrap();
        assert_eq!(found, Some(made), "node {ahead} is ahead");
        let newer = lists::write(two, &anna, "x", None).await.unwrap();
        two.presented_read_floor(NS).await.unwrap();
        let found = two.lookup_object_by_name(&anna, NS, "x").await.unwrap();
        assert_eq!(found, Some(newer), "node {ahead} is ahead");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_goes_on_through_every_node() {
    let three = Three::new();
    let anna = person("anna");
    let upload = three.begin(1, &anna, "large").await;
    let (one, two, last) = (three.node(1), three.node(2), three.node(3));
    two.upload_part(&upload, 1, b"taken back").await.unwrap();
    let first = last.upload_part(&upload, 1, b"first, ").await.unwrap();
    let second = two.upload_part(&upload, 2, b"second").await.unwrap();
    // The answer does not depend on the node.
    let same = one.upload_part(&upload, 2, b"second").await.unwrap();
    assert_eq!(same, second);
    two.upload_part(&upload, 3, b"not in the list")
        .await
        .unwrap();

    let wrong = listed(&[(1, &second), (2, &second)]);
    let refused = last.complete_parts(&upload, Some("large"), Some(&wrong));
    let refused = refused.await.unwrap_err();
    assert!(
        matches!(refused, GatewayError::InvalidArgument(_)),
        "{refused:?}"
    );
    let both = listed(&[(1, &first), (2, &second)]);
    let made = last.complete_parts(&upload, Some("large"), Some(&both));
    let made = made.await.unwrap();
    for node in [1, 2, 3] {
        assert_eq!(three.content(node, &anna, "large").await, b"first, second");
        let found = three
            .node(node)
            .lookup_object_by_name(&anna, NS, "large")
            .await;
        assert_eq!(found.unwrap(), Some(made));
        let again = three.node(node).complete_parts(&upload, None, None);
        assert_none(&again.await, "it is done");
    }

    let upload = three.begin(2, &anna, "ended").await;
    last.upload_part(&upload, 1, b"part").await.unwrap();
    one.abort_multipart(&upload).await.unwrap();
    for node in [1, 2, 3] {
        let late = three.node(node).upload_part(&upload, 2, b"late");
        assert_none(&late.await, "it is ended");
    }
}

/// `I-T1`, ADR-058 D6, ADR-059 D6.
#[tokio::test(flavor = "multi_thread")]
async fn an_upload_elsewhere_is_only_there_for_who_began_it() {
    let mut three = Three::new();
    let anna = person("anna");
    let upload = three.begin(1, &anna, "hers").await;
    let two = Arc::clone(three.node(2));
    two.upload_part(&upload, 1, b"hers").await.unwrap();

    let of = |who: Requester| Upload {
        who,
        ..upload.clone()
    };
    let other_tenant = OrgId(uuid::Uuid::from_u128(8));
    let others = [
        ("another tenant", of(Requester::unidentified(other_tenant))),
        ("somebody else", of(person("ben"))),
        ("nobody", of(Requester::unidentified(TENANT))),
        (
            "another name",
            Upload {
                name: Some("his".into()),
                ..upload.clone()
            },
        ),
        (
            "another bucket",
            Upload {
                namespace_id: NamespaceId(uuid::Uuid::from_u128(99)),
                ..upload.clone()
            },
        ),
    ];
    for (what, theirs) in &others {
        assert_none(&two.upload_part(theirs, 1, b"his").await, what);
        assert_none(&two.complete_parts(theirs, None, None).await, what);
        assert_none(&two.abort_multipart(theirs).await, what);
    }
    let renamed = two.complete_parts(&upload, Some("his"), None).await;
    assert_none(&renamed, "under another name");

    // Nor does the node that has it believe the other one which tenant's the bucket is, or look
    // for an upload that it does not have.
    let asked = OpenUpload {
        id: upload.id.clone(),
        tenant: TENANT,
        namespace: NS,
    };
    let (ask, at) = (&three.asks[1], NodeId(1));
    let looked = ask.look(at, &asked, 1).await.unwrap();
    assert_eq!(looked.part_length, 4);
    assert!(!format!("{looked:?}").contains("hers"));
    let wrong = [
        OpenUpload {
            tenant: other_tenant,
            ..asked.clone()
        },
        OpenUpload {
            namespace: NamespaceId(uuid::Uuid::from_u128(99)),
            ..asked.clone()
        },
    ];
    for wrong in &wrong {
        assert_none(&ask.look(at, wrong, 1).await, "look");
        let how = Completes {
            listed: None,
            rights: None,
            after: three.node(2).perspective_now().unwrap(),
        };
        assert_none(&ask.complete(at, wrong, how).await, "complete");
        assert_none(&ask.abort(at, wrong).await, "abort");
    }
    assert_none(&ask.look(NodeId(3), &asked, 1).await, "one hop, no more");

    two.complete_parts(&upload, Some("hers"), None)
        .await
        .unwrap();
    assert_eq!(three.content(2, &anna, "hers").await, b"hers");

    // Nobody is asked about a bucket that is not that tenant's: the answer does not depend on
    // whether the other node is there.
    three.kill(1);
    for (what, theirs) in [&others[0], &others[4]] {
        println!("{what}");
        let none = |answer: &_| assert_none(answer, "nobody is asked");
        every_answer(&two, theirs, none).await;
    }
}

/// `I-Acc3`: the node that is asked judges, each time.
#[tokio::test(flavor = "multi_thread")]
async fn an_upload_elsewhere_needs_the_right_to_its_name() {
    let three = Three::new();
    let anna = person("anna");
    let upload = three.begin(1, &anna, "x").await;
    let two = three.node(2);
    two.upload_part(&upload, 1, b"before").await.unwrap();
    three.rights.set(Some((Vec::new(), Source::Stored)));
    let part = two.upload_part(&upload, 2, b"after").await;
    assert!(matches!(part, Err(GatewayError::AccessDenied)), "{part:?}");
    let end = two.complete_parts(&upload, None, None).await;
    assert!(matches!(end, Err(GatewayError::AccessDenied)), "{end:?}");

    let everything = vec![anybody_does_everything()];
    three.rights.set(Some((everything, Source::Stored)));
    two.complete_parts(&upload, None, None).await.unwrap();
    assert_eq!(three.content(3, &anna, "x").await, b"before");

    // To end it takes away only what she sent herself.
    let upload = three.begin(1, &anna, "y").await;
    three.rights.set(Some((Vec::new(), Source::Stored)));
    two.abort_multipart(&upload).await.unwrap();
}

async fn every_answer(gw: &InMemoryGateway, upload: &Upload, is: fn(&Result<(), GatewayError>)) {
    is(&gw.upload_part(upload, 2, b"more").await.map(|_| ()));
    is(&gw.complete_parts(upload, None, None).await.map(|_| ()));
    is(&gw.abort_multipart(upload).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_away_may_come_back_and_one_that_is_gone_does_not() {
    let mut three = Three::new();
    let anna = person("anna");
    let upload = three.begin(1, &anna, "x").await;
    let two = Arc::clone(three.node(2));
    two.upload_part(&upload, 1, b"part").await.unwrap();

    three.kill(1);
    let away = |answer: &_| assert_not_now(answer, "away");
    every_answer(&two, &upload, away).await;
    // It was only the network.
    three.serve(1);
    let until = Instant::now() + Duration::from_secs(10);
    while let Err(why) = two.upload_part(&upload, 2, b"more").await {
        assert_not_now(&Err::<(), _>(why), "not yet");
        assert!(Instant::now() < until);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Started again, it has no upload any more.
    let gone = |answer: &_| assert_none(answer, "gone");
    three.kill(1);
    three.nodes[0] = three.gateway(1);
    three.serve(1);
    let until = Instant::now() + Duration::from_secs(10);
    while matches!(
        two.upload_part(&upload, 2, b"more").await,
        Err(GatewayError::ServiceUnavailable(_))
    ) {
        assert!(Instant::now() < until);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    every_answer(&two, &upload, gone).await;

    // An evicted node does not come back, whether it answers or not.
    let upload = three.begin(3, &anna, "y").await;
    three.members.0.lock().unwrap().retain(|node| *node != 3);
    every_answer(&two, &upload, gone).await;
    three.kill(3);
    every_answer(&two, &upload, gone).await;

    // Nor is there what no node gave.
    for id in [
        kiseki_gateway::upload_id::read(&upload.id).unwrap().0,
        &upload.id.replace(".3", ".77"),
        "x",
        "",
    ] {
        let made_up = Upload {
            id: id.to_owned(),
            ..upload.clone()
        };
        every_answer(&two, &made_up, gone).await;
    }
}

/// What the parts at another node have.
struct PartsAt(Arc<InMemoryGateway>);

#[async_trait::async_trait]
impl PartsElsewhere for PartsAt {
    fn parts(&self) -> HashMap<NamespaceId, u64> {
        let parts = self.0.compositions_handle().rooms().parts();
        parts.into_iter().collect()
    }
    async fn ask(&self) {}
}

/// `I-T2`: a part counts once, at the node that has the upload.
#[tokio::test(flavor = "multi_thread")]
async fn a_part_of_an_upload_elsewhere_counts_once() {
    let three = Three::new();
    let anna = person("anna");
    let (one, two) = (three.node(1), three.node(2));
    let limit = limit::Limit::on(NS);
    limit.set(100);
    two.set_control_read_index(Arc::new(limit));
    two.set_parts_elsewhere(Arc::new(PartsAt(Arc::clone(one))));
    let upload = three.begin(1, &anna, "x").await;
    two.upload_part(&upload, 1, &[1; 60]).await.unwrap();
    // In place of the first one: it takes 30 bytes more, and not 90.
    two.upload_part(&upload, 1, &[2; 90]).await.unwrap();
    let over = two.upload_part(&upload, 2, &[3; 11]).await;
    assert!(matches!(over, Err(GatewayError::QuotaExceeded)), "{over:?}");
    two.upload_part(&upload, 2, &[3; 10]).await.unwrap();
    let here = two.compositions_handle().rooms().parts();
    assert_eq!(here, [], "it counts where the upload is");
}
