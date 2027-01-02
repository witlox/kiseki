//! @lemma I-Acc1, I-Acc2, I-Acc3, I-Acc5. Every object verb of the native API acts as
//! whom the token names, and is refused to whoever has no right. ADR-059 D3, D6.
#![cfg(feature = "native")]
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/lists.rs"]
mod lists;

use kiseki_common::ids::CompositionId;
use kiseki_common::rights::Right;
use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::native::grpc::adapter::GrpcAdapter;
use kiseki_gateway::native::grpc::TonicPrincipal;
use kiseki_gateway::native::shown::Shown;
use kiseki_gateway::native::signing_keys::SigningKeys;
use kiseki_gateway::native::ServerImpl;
use kiseki_proto::native_contract::ConnectionId;
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::native as np;
use kiseki_proto::v1::native::gateway_data_service_client::GatewayDataServiceClient;
use kiseki_proto::v1::native::gateway_data_service_server::GatewayDataServiceServer;
use lists::{entry, list_of, makes, person, who, write, Cluster, Kept, ALL_OF_IT, NS, TENANT};
use tonic::transport::{Channel, Server};
use tonic::{Code, Request, Status};

/// Alice may make things, and read and list; what she makes is hers. Dave may read and
/// list. Bob gets as far as a name. The list says nothing of Mallory, nor of requests
/// without an identity.
struct There {
    _cluster: Cluster,
    gw: Arc<InMemoryGateway>,
    server: Arc<ServerImpl>,
}

fn there() -> There {
    let cluster = Cluster::new();
    let mut list = vec![makes("alice"), entry(who("bob"), Right::Pass, ALL_OF_IT)];
    for right in [Right::Pass, Right::Read, Right::List] {
        list.extend(["alice", "dave"].map(|name| entry(who(name), right, ALL_OF_IT)));
    }
    let gw = Arc::new(cluster.live(&Kept::stored(list)));
    let master = SystemMasterKey::new([0; 32], KeyEpoch(1));
    let keys = Arc::new(SigningKeys::new(&master, 60_000));
    There {
        _cluster: cluster,
        server: Arc::new(ServerImpl::new(Arc::clone(&gw) as _, keys)),
        gw,
    }
}

fn showing(token: &str) -> TonicPrincipal {
    let mut shown = Shown::default();
    if !token.is_empty() {
        shown.show(token.as_bytes());
    }
    let san = format!("spiffe://kiseki/tenant/{}", TENANT.0);
    TonicPrincipal::new(san, ConnectionId(1)).showing(shown)
}

/// A request that is none that was made before.
#[allow(clippy::unnecessary_wraps)] // As the field is.
fn control() -> Option<np::ControlFields> {
    let value = TENANT.0.to_string();
    Some(np::ControlFields {
        tenant_id: Some(pb::OrgId { value }),
        idempotency_key: uuid::Uuid::new_v4().as_bytes().to_vec(),
        ..Default::default()
    })
}

#[allow(clippy::unnecessary_wraps)] // As the field is.
fn namespace() -> Option<pb::NamespaceId> {
    let value = NS.0.to_string();
    Some(pb::NamespaceId { value })
}

impl There {
    /// Alice's file of that name, once it can be read here.
    async fn a_file(&self, name: &str) -> CompositionId {
        let id = write(&self.gw, &person("alice"), name, None).await;
        let id = id.unwrap();
        list_of(&self.gw, name, Some(id)).await;
        id
    }

    async fn get(&self, by: &TonicPrincipal, name: &str) -> Result<Vec<u8>, Status> {
        let get = np::GetObjectRequest {
            control: control(),
            namespace_id: namespace(),
            key: Some(np::get_object_request::Key::Name(name.into())),
            ..Default::default()
        };
        self.server.get_object(by, get).await.map(|got| got.data)
    }

    async fn head(&self, by: &TonicPrincipal, name: &str) -> Result<u64, Status> {
        let head = np::HeadObjectRequest {
            control: control(),
            namespace_id: namespace(),
            key: Some(np::head_object_request::Key::Name(name.into())),
        };
        self.server.head_object(by, head).await.map(|it| it.size)
    }

    async fn look_up(&self, by: &TonicPrincipal, name: &str) -> Result<(), Status> {
        let look = np::LookupByNameRequest {
            control: control(),
            namespace_id: namespace(),
            name: name.into(),
        };
        self.server.lookup_by_name(by, look).await.map(drop)
    }

    async fn list(&self, by: &TonicPrincipal) -> Result<Vec<String>, Status> {
        let list = np::ListObjectsRequest {
            control: control(),
            namespace_id: namespace(),
            ..Default::default()
        };
        let listed = self.server.list_objects(by, list).await?;
        Ok(listed.objects.into_iter().map(|o| o.name).collect())
    }

    async fn put(&self, by: &TonicPrincipal, name: &str) -> Result<(), Status> {
        let put = np::PutObjectRequest {
            control: control(),
            namespace_id: namespace(),
            name: name.into(),
            data: b"theirs".to_vec(),
        };
        self.server.put_object(by, put).await.map(drop)
    }

    async fn delete(&self, by: &TonicPrincipal, id: CompositionId) -> Result<bool, Status> {
        let value = id.0.to_string();
        let delete = np::DeleteObjectRequest {
            control: control(),
            namespace_id: namespace(),
            composition_id: Some(pb::CompositionId { value }),
        };
        let deleted = self.server.delete_object(by, delete).await;
        deleted.map(|it| it.removed)
    }

    async fn begin(&self, by: &TonicPrincipal, name: &str) -> Result<String, Status> {
        let init = np::InitMultipartRequest {
            control: control(),
            namespace_id: namespace(),
            name: name.into(),
        };
        let begun = self.server.init_multipart(by, init).await;
        begun.map(|it| it.upload_id)
    }

    async fn part(&self, by: &TonicPrincipal, upload: &str) -> Result<(), Status> {
        let header = np::PutPartHeader {
            control: control(),
            upload_id: upload.into(),
            part_number: 1,
        };
        let part = self.server.put_part_buffered(by, header, b"part".to_vec());
        part.await.map(drop)
    }

    async fn complete(&self, by: &TonicPrincipal, upload: &str) -> Result<(), Status> {
        let complete = np::CompleteMultipartRequest {
            control: control(),
            upload_id: upload.into(),
            parts: Vec::new(),
        };
        self.server.complete_multipart(by, complete).await.map(drop)
    }

    async fn abort(&self, by: &TonicPrincipal, upload: &str) -> Result<(), Status> {
        let abort = np::AbortMultipartRequest {
            control: control(),
            upload_id: upload.into(),
        };
        self.server.abort_multipart(by, abort).await.map(drop)
    }

    /// What each verb answers whoever shows that, about Alice's file and Alice's upload.
    async fn answers(&self, token: &str, file: CompositionId, upload: &str) -> [Answer; 11] {
        fn code<T>(told: Result<T, Status>) -> Answer {
            told.map(drop).map_err(|e| e.code())
        }
        let by = &showing(token);
        [
            code(self.get(by, "f").await),
            code(self.head(by, "f").await),
            code(self.look_up(by, "f").await),
            code(self.list(by).await),
            code(self.put(by, "f").await),
            code(self.put(by, "theirs").await),
            code(self.delete(by, file).await),
            code(self.begin(by, "theirs").await),
            code(self.part(by, upload).await),
            code(self.complete(by, upload).await),
            code(self.abort(by, upload).await),
        ]
    }
}

type Answer = Result<(), Code>;

#[tokio::test]
async fn every_object_verb_asks_who_the_token_names() {
    let there = there();
    let alice = &showing("person:alice");
    let file = there.a_file("f").await;
    let upload = there.begin(alice, "parts").await.unwrap();
    let ok: Answer = Ok(());
    let [no, none, wrong, later] = [
        Code::PermissionDenied,
        Code::NotFound,
        Code::Unauthenticated,
        Code::Unavailable,
    ]
    .map(Err);
    // get, head, look up, list; put over it, put beside it, delete; begin, part, complete, abort
    let table = [
        (
            "person:dave",
            [ok, ok, ok, ok, no, no, no, no, none, none, none],
        ),
        // To him it is not there, and what is not there is deleted already.
        (
            "person:bob",
            [none, none, none, no, no, no, ok, no, none, none, none],
        ),
        (
            "person:mallory",
            [no, no, no, no, no, no, no, no, none, none, none],
        ),
        ("", [no, no, no, no, no, no, no, no, none, none, none]),
        ("made up", [wrong; 11]),
        ("later", [later; 11]),
    ];
    for (token, expected) in table {
        let told = there.answers(token, file, &upload).await;
        assert_eq!(told, expected, "{token:?}");
    }
    let bob = &showing("person:bob");
    assert!(!there.delete(bob, file).await.unwrap(), "nothing is told");

    // None of them did anything.
    let dave = &showing("person:dave");
    let content = there.get(dave, "f").await.unwrap();
    assert_ne!(content, b"theirs");
    assert_eq!(there.list(dave).await.unwrap(), ["f"]);

    // And whoever may, does.
    let told = there.answers("person:alice", file, &upload).await;
    let all_but_the_last = [ok, ok, ok, ok, ok, ok, ok, ok, ok, ok, none];
    assert_eq!(told, all_but_the_last, "the upload is an object now");
    assert_eq!(there.get(dave, "parts").await.unwrap(), b"part");
    let upload = there.begin(alice, "more").await.unwrap();
    there.abort(alice, &upload).await.unwrap();
}

/// The same request, with that token as gRPC carries one.
fn with_token<T>(token: &str, message: T) -> Request<T> {
    let mut request = Request::new(message);
    if !token.is_empty() {
        let bearer = format!("Bearer {token}").parse().unwrap();
        request.metadata_mut().insert("authorization", bearer);
    }
    request
}

async fn get_in_pieces(
    client: &mut GatewayDataServiceClient<Channel>,
    token: &str,
    name: &str,
) -> Result<Vec<u8>, Status> {
    let get = np::GetObjectRequest {
        control: control(),
        namespace_id: namespace(),
        key: Some(np::get_object_request::Key::Name(name.into())),
        ..Default::default()
    };
    let mut pieces = client.get_object_stream(with_token(token, get)).await?;
    let mut got = Vec::new();
    while let Some(piece) = pieces.get_mut().message().await? {
        if let Some(np::get_object_chunk::Kind::Data(data)) = piece.kind {
            got.extend(data);
        }
    }
    Ok(got)
}

async fn put_in_pieces(
    client: &mut GatewayDataServiceClient<Channel>,
    token: &str,
    name: &str,
) -> Result<(), Status> {
    use np::put_object_chunk::Kind;
    let first = np::PutObjectRequest {
        control: control(),
        namespace_id: namespace(),
        name: name.into(),
        data: Vec::new(),
    };
    let pieces = [
        Kind::First(first),
        Kind::Data(b"in ".to_vec()),
        Kind::Data(b"pieces".to_vec()),
        Kind::Commit(np::PutObjectCommit {}),
    ];
    let pieces = pieces.map(|kind| np::PutObjectChunk { kind: Some(kind) });
    let pieces = with_token(token, tokio_stream::iter(pieces));
    client.put_object_stream(pieces).await.map(drop)
}

/// @lemma I-Acc1, I-Acc2, I-Acc3. An object that goes over gRPC in pieces, too.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_in_pieces_asks_who_the_token_names() {
    let there = there();
    there.a_file("f").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let service = GatewayDataServiceServer::new(GrpcAdapter::new(Arc::clone(&there.server)));
    let arriving = tokio_stream::wrappers::TcpListenerStream::new(listener);
    let server = Server::builder().add_service(service);
    tokio::spawn(server.serve_with_incoming(arriving));
    let mut client = GatewayDataServiceClient::connect(address).await.unwrap();

    let [no, none, wrong] = [
        Code::PermissionDenied,
        Code::NotFound,
        Code::Unauthenticated,
    ];
    // get, put
    let table = [
        ("person:dave", [None, Some(no)]),
        ("person:bob", [Some(none), Some(no)]),
        ("person:mallory", [Some(no), Some(no)]),
        ("", [Some(no), Some(no)]),
        ("made up", [Some(wrong), Some(wrong)]),
        ("person:alice", [None, None]),
    ];
    for (token, expected) in table {
        let got = get_in_pieces(&mut client, token, "f").await;
        let put = put_in_pieces(&mut client, token, "beside").await;
        let told = [got.err(), put.err()].map(|no| no.map(|no| no.code()));
        assert_eq!(told, expected, "{token:?}");
    }
    let dave = &showing("person:dave");
    assert_eq!(there.get(dave, "beside").await.unwrap(), b"in pieces");
    let content = there.get(dave, "f").await.unwrap();
    let in_pieces = get_in_pieces(&mut client, "person:dave", "f").await;
    assert_eq!(in_pieces.unwrap(), content);
}

/// `I-NG2`, clause (A): what comes in pieces is there when its `Commit` was answered, and
/// not before. A stream that ends early, or whose client goes away, leaves nothing, and the
/// same request made again is a new one.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_without_its_commit_is_never_there() {
    use np::put_object_chunk::Kind;
    let there = there();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let service = GatewayDataServiceServer::new(GrpcAdapter::new(Arc::clone(&there.server)));
    let arriving = tokio_stream::wrappers::TcpListenerStream::new(listener);
    tokio::spawn(
        Server::builder()
            .add_service(service)
            .serve_with_incoming(arriving),
    );
    let mut client = GatewayDataServiceClient::connect(address).await.unwrap();
    let alice = &showing("person:alice");

    let mut pieces = vec![Kind::First(np::PutObjectRequest {
        control: control(),
        namespace_id: namespace(),
        name: "cut-off".into(),
        data: Vec::new(),
    })];
    pieces.extend((0..8).map(|n| Kind::Data(vec![n; 1 << 20])));
    let chunks = |pieces: &[Kind]| {
        let of = pieces.iter().cloned();
        of.map(|kind| np::PutObjectChunk { kind: Some(kind) })
            .collect::<Vec<_>>()
    };
    let nothing = || async {
        assert_eq!(
            there.get(alice, "cut-off").await.unwrap_err().code(),
            Code::NotFound
        );
        assert_eq!(there.list(alice).await.unwrap(), Vec::<String>::new());
    };

    let early = with_token("person:alice", tokio_stream::iter(chunks(&pieces)));
    let told = client.put_object_stream(early).await.unwrap_err();
    assert_eq!(told.code(), Code::Aborted, "{told:?}");
    nothing().await;

    // It sends all of it but the last piece, and is gone.
    let (pass, sent) = tokio::sync::mpsc::channel(1);
    let arriving = tokio_stream::wrappers::ReceiverStream::new(sent);
    let mut other = client.clone();
    let call = tokio::spawn(async move {
        other
            .put_object_stream(with_token("person:alice", arriving))
            .await
    });
    for chunk in chunks(&pieces) {
        pass.send(chunk).await.unwrap();
    }
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    nothing().await;

    pieces.push(Kind::Commit(np::PutObjectCommit {}));
    let whole = with_token("person:alice", tokio_stream::iter(chunks(&pieces)));
    client.put_object_stream(whole).await.unwrap();
    assert_eq!(there.get(alice, "cut-off").await.unwrap().len(), 8 << 20);
}
