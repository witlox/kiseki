//! @lemma I-NG7. What a client asks of the native API, which a FUSE mount uses too, leaves
//! one record for each request, which says what it was about and how it ended, and never a
//! name.
#![cfg(feature = "native")]
#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::sync::Arc;

#[path = "common/edge.rs"]
mod edge;
#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/lists.rs"]
mod lists;
#[path = "common/records.rs"]
mod records;

use edge::Records;
use kiseki_audit::operations::{Operation, Outcome, Record, Surface};
use kiseki_common::ids::CompositionId;
use kiseki_common::rights::{Right, Source, Who};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::native::grpc::adapter::GrpcAdapter;
use kiseki_gateway::native::grpc::TonicPrincipal;
use kiseki_gateway::native::shown::Shown;
use kiseki_gateway::native::signing_keys::SigningKeys;
use kiseki_gateway::native::ServerImpl;
use kiseki_proto::native_contract::ConnectionId;
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::native as np;
use lists::{entry, Cluster, Kept, ALL_OF_IT, NS, TENANT};
use tonic::{Code, Status};

struct There {
    _cluster: Cluster,
    rights: Arc<Kept>,
    records: Records,
    server: Arc<ServerImpl>,
}

/// Reads are switched on.
fn there() -> There {
    let cluster = Cluster::new();
    let rights = Kept::stored(vec![lists::anybody_does_everything()]);
    let gw = Arc::new(cluster.live(&rights));
    gw.set_rights_records(Arc::new(records::Records));
    let master = SystemMasterKey::new([0; 32], KeyEpoch(1));
    let keys = Arc::new(SigningKeys::new(&master, 60_000));
    let records = Records::new();
    records.reads(true);
    let server = ServerImpl::new(gw as _, keys);
    There {
        _cluster: cluster,
        rights,
        server: Arc::new(server.with_recording(Some(records.edge(Surface::Native)))),
        records,
    }
}

/// I-NG9, whatever brings the request. That it was refused is on record too.
#[tokio::test]
async fn one_request_brings_64_mib_at_most() {
    let there = there();
    let put = |bytes| np::PutObjectRequest {
        control: control(),
        namespace_id: ns(),
        name: "large".into(),
        data: vec![7; bytes],
    };
    let part = |bytes| {
        let header = np::PutPartHeader {
            control: control(),
            ..Default::default()
        };
        (header, vec![7; bytes])
    };
    let write = |bytes| np::WriteRequest {
        control: control(),
        namespace_id: ns(),
        node: root(),
        data: vec![7; bytes],
        ..Default::default()
    };
    let most = 64 << 20;
    let taken = there.server.put_object(&by(None), put(most)).await;
    assert_eq!(there.one(&taken).outcome, Outcome::Done, "{taken:?}");
    for bytes in [most, most + 1] {
        let (header, data) = part(bytes);
        let part = there
            .server
            .put_part_buffered(&by(None), header, data)
            .await;
        let write = there.server.write(&by(None), write(bytes)).await;
        // Neither the upload nor the file is there.
        let (part, write) = (part.unwrap_err(), write.unwrap_err());
        there.records.take();
        for refused in [part, write] {
            let of_size = refused.message().contains("stream_cap_exceeded");
            assert_eq!(of_size, bytes > most, "{refused:?}");
        }
    }
    let refused = there.server.put_object(&by(None), put(most + 1)).await;
    let record = there.one(&refused);
    assert_eq!(refused.unwrap_err().code(), Code::OutOfRange);
    assert_eq!(
        (record.operation, record.outcome),
        (Operation::Write, Outcome::Invalid)
    );

    // A stream that is cut off.
    let (by, control) = (by(None), control());
    let why = Status::out_of_range("stream_cap_exceeded");
    let refused = there
        .server
        .stream_refused(&by, &control, Operation::UploadPart, why);
    let refused: Result<(), Status> = Err(refused.await);
    let record = there.one(&refused);
    assert_eq!(
        (record.operation, record.outcome),
        (Operation::UploadPart, Outcome::Invalid)
    );
}

/// I-NG9, over the wire. A stream that is refused before its end was a request too, also
/// if the decoder refuses the frame, and data beside what is counted is not dropped.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_is_refused_leaves_one_record() {
    use np::gateway_data_service_client::GatewayDataServiceClient;
    use np::gateway_data_service_server::GatewayDataServiceServer;
    use np::put_object_chunk::Kind;
    let there = there();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let adapter = GrpcAdapter::new(Arc::clone(&there.server));
    let service = GatewayDataServiceServer::new(adapter).max_decoding_message_size(1 << 20);
    let arriving = tokio_stream::wrappers::TcpListenerStream::new(listener);
    let server = tonic::transport::Server::builder().add_service(service);
    tokio::spawn(server.serve_with_incoming(arriving));
    let mut client = GatewayDataServiceClient::connect(address).await.unwrap();

    let first = |data| {
        Kind::First(np::PutObjectRequest {
            control: control(),
            namespace_id: ns(),
            name: "f".into(),
            data,
        })
    };
    let commit = || Kind::Commit(np::PutObjectCommit::default());
    let table = [
        (
            vec![first(vec![1]), Kind::Data(vec![2]), commit()],
            Code::InvalidArgument,
        ),
        (vec![first(vec![]), first(vec![])], Code::InvalidArgument),
        (
            vec![first(vec![]), Kind::Data(vec![2; 2 << 20]), commit()],
            Code::OutOfRange,
        ),
    ];
    for (pieces, code) in table {
        let pieces = pieces.into_iter();
        let pieces = pieces.map(|kind| np::PutObjectChunk { kind: Some(kind) });
        let refused = client.put_object_stream(tokio_stream::iter(pieces.collect::<Vec<_>>()));
        let refused = refused.await.map(drop);
        let record = there.one(&refused);
        let why = refused.unwrap_err();
        assert_eq!(why.code(), code, "{why:?}");
        assert_eq!(
            (record.operation, record.outcome),
            (Operation::Write, Outcome::Invalid)
        );
        if code == Code::OutOfRange {
            assert!(why.message().contains("stream_cap_exceeded"), "{why:?}");
        }
    }

    let header = np::PutPartHeader {
        control: control(),
        ..Default::default()
    };
    let pieces = [
        np::put_part_chunk::Kind::Header(header),
        np::put_part_chunk::Kind::Data(vec![2; 2 << 20]),
    ];
    let pieces = pieces.map(|kind| np::PutPartChunk { kind: Some(kind) });
    let refused = client.put_part(tokio_stream::iter(pieces)).await.map(drop);
    let record = there.one(&refused);
    assert_eq!(refused.unwrap_err().code(), Code::OutOfRange);
    assert_eq!(record.operation, Operation::UploadPart);
}

/// What is made is hers, so she may change its rights.
const ALICE: &str = "person:alice";
const WORKFLOW: uuid::Uuid = uuid::Uuid::from_u128(99);

#[allow(clippy::unnecessary_wraps)] // As the field is.
fn control() -> Option<np::ControlFields> {
    let value = TENANT.0.to_string();
    Some(np::ControlFields {
        tenant_id: Some(pb::OrgId { value }),
        idempotency_key: uuid::Uuid::new_v4().as_bytes().to_vec(),
        workflow_ref: WORKFLOW.to_string(),
        ..Default::default()
    })
}

#[allow(clippy::unnecessary_wraps)] // As the field is.
fn ns() -> Option<pb::NamespaceId> {
    let value = NS.0.to_string();
    Some(pb::NamespaceId { value })
}

fn san(tenant: u128) -> String {
    format!("spiffe://kiseki/tenant/{}", uuid::Uuid::from_u128(tenant))
}

fn by(token: Option<&str>) -> TonicPrincipal {
    let mut shown = Shown::default();
    if let Some(token) = token {
        shown.show(token.as_bytes());
    }
    TonicPrincipal::new(san(7), ConnectionId(1)).showing(shown)
}

fn object(id: Option<&pb::CompositionId>) -> CompositionId {
    CompositionId(id.unwrap().value.parse().unwrap())
}

#[allow(clippy::unnecessary_wraps)] // As the field is.
fn root() -> Option<np::Node> {
    let kind = np::NodeKind::Root.into();
    Some(np::Node { kind, id: vec![] })
}

impl There {
    /// The one record that `answered` left.
    fn one<T>(&self, answered: &Result<T, Status>) -> Record {
        let why = answered.as_ref().err();
        let mut records = self.records.take();
        assert_eq!(records.len(), 1, "{why:?} {records:?}");
        records.remove(0)
    }

    async fn put(&self, name: &str) -> Result<CompositionId, Status> {
        self.put_as(&by(None), name).await
    }

    async fn put_as(&self, by: &TonicPrincipal, name: &str) -> Result<CompositionId, Status> {
        let put = np::PutObjectRequest {
            control: control(),
            namespace_id: ns(),
            name: name.into(),
            data: b"12345".to_vec(),
        };
        let put = self.server.put_object(by, put).await;
        put.map(|put| object(put.composition_id.as_ref()))
    }

    async fn get(&self, name: &str) -> Result<np::GetObjectResponse, Status> {
        let get = np::GetObjectRequest {
            control: control(),
            namespace_id: ns(),
            key: Some(np::get_object_request::Key::Name(name.into())),
            ..Default::default()
        };
        self.server.get_object(&by(None), get).await
    }

    async fn delete(&self, id: CompositionId) -> Result<np::DeleteObjectResponse, Status> {
        let delete = np::DeleteObjectRequest {
            control: control(),
            namespace_id: ns(),
            composition_id: Some(pb::CompositionId {
                value: id.0.to_string(),
            }),
        };
        self.server.delete_object(&by(None), delete).await
    }
}

/// Calls the verb, and adds it to the ones that were called.
macro_rules! ask {
    ($there:ident, $asked:ident, $verb:ident, $request:expr) => {{
        $asked.insert(stringify!($verb).replace('_', ""));
        let answer = $there.server.$verb(&by(Some(ALICE)), $request).await;
        let record = $there.one(&answer);
        assert_eq!(record.workflow, Some(WORKFLOW));
        assert_eq!(record.namespace, Some(NS), "{}", stringify!($verb));
        assert!(!format!("{record:?}").contains("secret"));
        let is = (record.operation, record.outcome, record.bytes);
        (answer, is, record.object)
    }};
}

/// Those that are about no data: leases have records of their own (I-NG23), as have passes.
const NOT_OF_DATA: [&str; 9] = [
    "getcachepolicy",
    "acquirelease",
    "renewfilelease",
    "releasefilelease",
    "renewlease",
    "releaselease",
    "gettenantkeystate",
    "getnfspass",
    "gettopology",
];

/// These need a log with pins. What they leave is asked for in `read_pins.rs`
/// (`a_client_reads_by_a_pin`), over both bindings.
const BY_A_PIN: [&str; 5] = [
    "makereadpin",
    "releasereadpin",
    "getobjectbypin",
    "headobjectbypin",
    "listobjectsbypin",
];

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)] // Every verb once.
async fn each_verb_leaves_one_record() {
    use Operation as Op;
    use Outcome::Done;
    let there = there();
    let mut asked = BTreeSet::new();

    // Objects.
    let put = np::PutObjectRequest {
        control: control(),
        namespace_id: ns(),
        name: "secret-name".into(),
        data: b"12345".to_vec(),
    };
    let (put, is, seen) = ask!(there, asked, put_object, put);
    let id = object(put.unwrap().composition_id.as_ref());
    assert_eq!((is, seen), ((Op::Write, Done, 5), Some(id)));
    let get = np::GetObjectRequest {
        control: control(),
        namespace_id: ns(),
        key: Some(np::get_object_request::Key::Name("secret-name".into())),
        ..Default::default()
    };
    let (_, is, seen) = ask!(there, asked, get_object, get);
    assert_eq!((is, seen), ((Op::Read, Done, 5), Some(id)));
    let sealed = np::ReadSealedRequest {
        control: control(),
        namespace_id: ns(),
        key: Some(np::read_sealed_request::Key::Name("secret-name".into())),
        from: 0,
    };
    // What is given is in `sealed_read.rs`.
    let (_, is, _) = ask!(there, asked, read_sealed, sealed.clone());
    assert_eq!(is, (Op::ReadSealed, Outcome::NotPermitted, 0));
    let (_, is, _) = ask!(there, asked, read_sealed_keys, sealed);
    assert_eq!(is, (Op::ReadSealed, Outcome::NotPermitted, 0));
    let head = np::HeadObjectRequest {
        control: control(),
        namespace_id: ns(),
        key: Some(np::head_object_request::Key::Name("secret-name".into())),
    };
    let (_, is, seen) = ask!(there, asked, head_object, head);
    assert_eq!((is, seen), ((Op::Look, Done, 0), Some(id)));
    let look = np::LookupByNameRequest {
        control: control(),
        namespace_id: ns(),
        name: "secret-name".into(),
    };
    let (_, is, seen) = ask!(there, asked, lookup_by_name, look);
    assert_eq!((is, seen), ((Op::Look, Done, 0), Some(id)));
    let list = np::ListObjectsRequest {
        control: control(),
        namespace_id: ns(),
        ..Default::default()
    };
    let (_, is, _) = ask!(there, asked, list_objects, list);
    assert_eq!(is, (Op::List, Done, 0));
    let delete = np::DeleteObjectRequest {
        control: control(),
        namespace_id: ns(),
        composition_id: Some(pb::CompositionId {
            value: id.0.to_string(),
        }),
    };
    let (_, is, seen) = ask!(there, asked, delete_object, delete.clone());
    assert_eq!((is, seen), ((Op::Delete, Done, 0), Some(id)));
    // The client is told that all is well.
    let (again, is, _) = ask!(there, asked, delete_object, delete);
    assert!(!again.unwrap().removed);
    assert_eq!(is, (Op::Delete, Outcome::NotThere, 0));

    // Uploads.
    let init = np::InitMultipartRequest {
        control: control(),
        namespace_id: ns(),
        name: "secret-big".into(),
    };
    let (init, is, _) = ask!(there, asked, init_multipart, init);
    assert_eq!(is, (Op::StartUpload, Done, 0));
    let upload_id = init.unwrap().upload_id;
    asked.insert("putpart".into());
    let part = np::PutPartHeader {
        control: control(),
        upload_id: upload_id.clone(),
        part_number: 1,
    };
    let data = b"part".to_vec();
    let sent = there
        .server
        .put_part_buffered(&by(Some(ALICE)), part, data)
        .await;
    let part = there.one(&sent);
    assert_eq!(
        (part.operation, part.outcome, part.bytes),
        (Op::UploadPart, Done, 4)
    );
    assert_eq!(part.namespace, Some(NS));
    let complete = np::CompleteMultipartRequest {
        control: control(),
        upload_id: upload_id.clone(),
        parts: vec![],
    };
    let (whole, is, seen) = ask!(there, asked, complete_multipart, complete);
    let whole = object(whole.unwrap().composition_id.as_ref());
    assert_eq!((is, seen), ((Op::CompleteUpload, Done, 0), Some(whole)));
    let init = np::InitMultipartRequest {
        control: control(),
        namespace_id: ns(),
        name: "secret-other".into(),
    };
    let (init, _, _) = ask!(there, asked, init_multipart, init);
    let abort = np::AbortMultipartRequest {
        control: control(),
        upload_id: init.unwrap().upload_id,
    };
    let (_, is, _) = ask!(there, asked, abort_multipart, abort);
    assert_eq!(is, (Op::AbortUpload, Done, 0));

    // Files.
    let mkdir = np::MkdirRequest {
        control: control(),
        namespace_id: ns(),
        parent: root(),
        name: "secret-dir".into(),
        ..Default::default()
    };
    let (_, is, seen) = ask!(there, asked, mkdir, mkdir);
    assert_eq!(is, (Op::Create, Done, 0));
    assert!(seen.is_some());
    let link = np::SymlinkRequest {
        control: control(),
        namespace_id: ns(),
        parent: root(),
        name: "secret-link".into(),
        target: "secret-target".into(),
    };
    let (link, is, _) = ask!(there, asked, symlink, link);
    assert_eq!(is, (Op::Create, Done, 0));
    let readlink = np::ReadlinkRequest {
        control: control(),
        namespace_id: ns(),
        node: link.unwrap().attr.unwrap().node,
    };
    let (_, is, _) = ask!(there, asked, readlink, readlink);
    assert_eq!(is, (Op::Look, Done, 0));
    let create = np::CreateRequest {
        control: control(),
        namespace_id: ns(),
        parent: root(),
        name: "secret-file".into(),
        mode: np::CreateMode::Open.into(),
        ..Default::default()
    };
    let (made, is, _) = ask!(there, asked, create, create);
    assert_eq!(is, (Op::Create, Done, 0));
    let node = made.unwrap().attr.unwrap().node;
    let write = np::WriteRequest {
        control: control(),
        namespace_id: ns(),
        node: node.clone(),
        offset: 0,
        data: b"1234567".to_vec(),
        stable: false,
    };
    let (_, is, seen) = ask!(there, asked, write, write);
    assert_eq!(is, (Op::Write, Done, 7));
    assert!(seen.is_some());
    let fsync = np::FsyncRequest {
        control: control(),
        namespace_id: ns(),
        node: node.clone(),
    };
    let (_, is, seen) = ask!(there, asked, fsync, fsync);
    assert_eq!(is, (Op::Write, Done, 0));
    assert!(seen.is_some());
    let read = np::ReadRequest {
        control: control(),
        namespace_id: ns(),
        node: node.clone(),
        offset: 2,
        length: 3,
    };
    let (_, is, seen) = ask!(there, asked, read, read);
    assert_eq!(is, (Op::Read, Done, 3));
    assert!(seen.is_some());
    // Without content it is a look, however new the answer is.
    for (strict, length, op) in [
        (true, 3, Op::Read),
        (true, 0, Op::Look),
        (false, 0, Op::Look),
    ] {
        let read = np::ReadVersionRequest {
            control: control(),
            namespace_id: ns(),
            node: node.clone(),
            offset: 2,
            length,
            version: None,
            strict,
        };
        let (_, is, seen) = ask!(there, asked, read_version, read);
        assert_eq!(is, (op, Done, length));
        assert!(seen.is_some());
    }
    let getattr = np::GetattrRequest {
        control: control(),
        namespace_id: ns(),
        node: node.clone(),
    };
    let (_, is, seen) = ask!(there, asked, getattr, getattr);
    assert_eq!(is, (Op::Look, Done, 0));
    assert!(seen.is_some());
    let access = np::AccessRequest {
        control: control(),
        namespace_id: ns(),
        node: node.clone(),
    };
    let (_, is, _) = ask!(there, asked, access, access);
    assert_eq!(is, (Op::Look, Done, 0));
    for (update, operation) in [
        ((Some(3), None), Op::SetAttributes),
        ((None, Some(0o640)), Op::ChangeRights),
        ((Some(2), Some(0o600)), Op::ChangeRights),
    ] {
        let setattr = np::SetattrRequest {
            control: control(),
            namespace_id: ns(),
            node: node.clone(),
            update: Some(np::AttrUpdate {
                size: update.0,
                mode: update.1,
            }),
        };
        let (changed, is, seen) = ask!(there, asked, setattr, setattr);
        assert_eq!(is, (operation, Done, 0), "{update:?} {changed:?}");
        assert!(seen.is_some());
    }
    let rights = np::GetFileRightsRequest {
        control: control(),
        namespace_id: ns(),
        node: node.clone(),
    };
    let (_, is, _) = ask!(there, asked, get_file_rights, rights);
    assert_eq!(is, (Op::Look, Done, 0));
    let give = np::SetFileRightsRequest {
        control: control(),
        namespace_id: ns(),
        node: node.clone(),
        to: Some(np::set_file_rights_request::To::Owner(pb::NamedByIssuer {
            issuer: "https://secret-issuer".into(),
            name: "secret-person".into(),
        })),
    };
    let (_, is, _) = ask!(there, asked, set_file_rights, give);
    assert_eq!(is, (Op::ChangeRights, Done, 0));
    let read_dir = np::ReadDirRequest {
        control: control(),
        namespace_id: ns(),
        node: root(),
        after: String::new(),
    };
    let (_, is, _) = ask!(there, asked, read_dir, read_dir);
    assert_eq!(is, (Op::List, Done, 0));
    let look = np::PathLookupRequest {
        control: control(),
        namespace_id: ns(),
        parent: root(),
        name: "secret-file".into(),
    };
    let (_, is, seen) = ask!(there, asked, path_lookup, look.clone());
    assert_eq!(is, (Op::Look, Done, 0));
    assert!(seen.is_some());
    let missing = np::PathLookupRequest {
        name: "secret-none".into(),
        ..look
    };
    let (_, is, seen) = ask!(there, asked, path_lookup, missing);
    assert_eq!((is, seen), ((Op::Look, Outcome::NotThere, 0), None));
    let rename = np::RenameRequest {
        control: control(),
        namespace_id: ns(),
        src_parent: root(),
        src_name: "secret-file".into(),
        dst_parent: root(),
        dst_name: "secret-moved".into(),
    };
    let (_, is, seen) = ask!(there, asked, rename_within_shard, rename);
    assert_eq!(is, (Op::Rename, Done, 0));
    assert!(seen.is_some());
    let unlink = np::UnlinkRequest {
        control: control(),
        namespace_id: ns(),
        parent: root(),
        name: "secret-moved".into(),
    };
    let (_, is, seen) = ask!(there, asked, unlink, unlink);
    assert_eq!(is, (Op::Delete, Done, 0));
    assert!(seen.is_some());
    let rmdir = np::RmdirRequest {
        control: control(),
        namespace_id: ns(),
        parent: root(),
        name: "secret-dir".into(),
    };
    let (_, is, _) = ask!(there, asked, rmdir, rmdir);
    assert_eq!(is, (Op::Delete, Done, 0));

    // A stream is one call of the verb without it.
    let proto = include_str!("../../../specs/architecture/proto/kiseki/v1/gateway_data.proto");
    let verbs = proto
        .lines()
        .filter_map(|line| line.trim().strip_prefix("rpc "));
    let verbs = verbs.map(|line| line.split('(').next().unwrap().to_lowercase());
    let verbs = verbs.map(|verb| verb.trim_end_matches("stream").to_owned());
    // It needs a log with leases: see `leases.rs` (`the_record_of_a_change_says_its_token`).
    asked.insert("underlease".into());
    asked.extend(NOT_OF_DATA.map(str::to_owned));
    asked.extend(BY_A_PIN.map(str::to_owned));
    assert_eq!(asked, verbs.collect::<BTreeSet<_>>());
}

/// Reads are switched off. Whoever may not know that a thing is there is told that it is not,
/// and the tenant's records say how it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_is_recorded_also_if_the_client_is_told_something_else() {
    let there = there();
    there.records.reads(false);
    there.one(&there.put("k").await);
    there.get("k").await.unwrap();
    assert_eq!(there.get("none").await.unwrap_err().code(), Code::NotFound);
    assert_eq!(there.records.take(), []);
    for (name, rights, told) in [
        ("shown", vec![Right::List], Code::PermissionDenied),
        ("hidden", vec![], Code::NotFound),
    ] {
        let rights = [vec![Right::Pass, Right::Add], rights].concat();
        let list = rights
            .iter()
            .map(|right| entry(Who::Anyone, *right, ALL_OF_IT));
        there.rights.set(Some((list.collect(), Source::Stored)));
        let made = there.put(name).await;
        there.one(&made);
        let made = made.unwrap();
        let got = there.get(name).await;
        let record = there.one(&got);
        assert_eq!(got.unwrap_err().code(), told, "{name}");
        assert_eq!(
            (record.outcome, record.object),
            (Outcome::NotPermitted, Some(made)),
            "{name}"
        );
        let record = there.one(&there.delete(made).await);
        assert_eq!(record.outcome, Outcome::NotPermitted, "{name}");
    }
}

/// The size is set, and then bob may not change the mode, which the record says. The other
/// way round somebody who may do both could take from themselves what the size needs.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_that_took_effect_in_part_is_recorded_as_that() {
    let there = there();
    let set = |node: Option<np::Node>, size, mode| np::SetattrRequest {
        control: control(),
        namespace_id: ns(),
        node,
        update: Some(np::AttrUpdate {
            size: Some(size),
            mode: Some(mode),
        }),
    };
    let (alice, bob) = (by(Some(ALICE)), by(Some("person:bob")));
    let list = [Right::Pass, Right::Add, Right::Read, Right::Write];
    let list = list.map(|right| entry(Who::Anyone, right, ALL_OF_IT));
    there.rights.set(Some((list.to_vec(), Source::Stored)));
    let new_file = |mode: np::CreateMode| np::CreateRequest {
        control: control(),
        namespace_id: ns(),
        parent: root(),
        name: "f".into(),
        mode: mode.into(),
        ..Default::default()
    };
    let made = there
        .server
        .create(&alice, new_file(np::CreateMode::Open))
        .await;
    there.one(&made);
    let file = made.unwrap().attr.unwrap().node;
    let changed = there
        .server
        .setattr(&bob, set(file.clone(), 3, 0o777))
        .await;
    assert_eq!(changed.as_ref().unwrap_err().code(), Code::PermissionDenied);
    let record = there.one(&changed);
    assert_eq!(
        (record.operation, record.outcome),
        (Operation::ChangeRights, Outcome::InPart)
    );
    let everything = vec![lists::anybody_does_everything()];
    there.rights.set(Some((everything, Source::Stored)));
    let mut another = new_file(np::CreateMode::Open);
    another.name = "g".into();
    let made = there.server.create(&alice, another).await;
    there.one(&made);
    let file = made.unwrap().attr.unwrap().node;
    let changed = there.server.setattr(&bob, set(file, 2, 0o600)).await;
    assert_eq!(there.one(&changed).outcome, Outcome::Done);
    let attr = changed.unwrap().attr.unwrap();
    assert_eq!((attr.size, attr.mode & 0o777), (2, 0o600));

    // A directory has no size, so its mode is not changed either.
    let mkdir = np::MkdirRequest {
        control: control(),
        namespace_id: ns(),
        parent: root(),
        name: "d".into(),
        ..Default::default()
    };
    let made = there.server.mkdir(&alice, mkdir).await;
    there.one(&made);
    let dir = made.unwrap().attr.unwrap();
    let changed = there
        .server
        .setattr(&alice, set(dir.node.clone(), 2, 0o700))
        .await;
    assert_eq!(there.one(&changed).outcome, Outcome::Conflict);
    let now = np::GetattrRequest {
        control: control(),
        namespace_id: ns(),
        node: dir.node,
    };
    let now = there.server.getattr(&alice, now).await.unwrap();
    assert_eq!(now.attr.unwrap().mode, dir.mode);
}

/// It names its tenant, so it is that tenant's.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_makes_no_sense_is_recorded() {
    let there = there();
    let by = by(Some(ALICE));
    let mut without_key = control();
    without_key.as_mut().unwrap().idempotency_key = vec![];
    let look = np::LookupByNameRequest {
        control: without_key.clone(),
        namespace_id: ns(),
        name: "k".into(),
    };
    let looked = there.server.lookup_by_name(&by, look).await;
    assert_eq!(there.one(&looked).outcome, Outcome::Invalid);
    let create = np::CreateRequest {
        control: without_key.clone(),
        namespace_id: ns(),
        parent: root(),
        name: "k".into(),
        mode: np::CreateMode::Open.into(),
        ..Default::default()
    };
    let made = there.server.create(&by, create.clone()).await;
    assert_eq!(there.one(&made).outcome, Outcome::Invalid);
    let part = np::PutPartHeader {
        control: without_key,
        ..Default::default()
    };
    let sent = there.server.put_part_buffered(&by, part, vec![]).await;
    let why = sent.as_ref().unwrap_err().message().to_owned();
    assert!(why.contains("idempotency_key"), "{why}");
    assert_eq!(there.one(&sent).outcome, Outcome::Invalid);
    for mode in [np::CreateMode::Unspecified, np::CreateMode::Exclusive] {
        let create = np::CreateRequest {
            control: control(),
            mode: mode.into(),
            ..create.clone()
        };
        let made = there.server.create(&by, create).await;
        assert_eq!(there.one(&made).outcome, Outcome::Invalid, "{mode:?}");
    }
    let nothing = np::SetFileRightsRequest {
        control: control(),
        namespace_id: ns(),
        node: root(),
        to: None,
    };
    let told = there.server.set_file_rights(&by, nothing).await;
    assert_eq!(there.one(&told).outcome, Outcome::Invalid);
}

/// Reads are switched off. A listing that shows nothing because nobody may know what is there
/// is a refusal, as is a part of somebody else's upload.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_hidden_is_recorded_as_a_refusal() {
    let there = there();
    there.records.reads(false);
    let rights = [Right::Pass, Right::Add];
    let list = rights.map(|right| entry(Who::Anyone, right, ALL_OF_IT));
    there.rights.set(Some((list.to_vec(), Source::Stored)));
    there.one(&there.put("d/k").await);
    let list = |prefix: &str| np::ListObjectsRequest {
        control: control(),
        namespace_id: ns(),
        prefix: prefix.into(),
        ..Default::default()
    };
    let (alice, bob) = (by(Some(ALICE)), by(Some("person:bob")));
    let shown = there.server.list_objects(&bob, list("d/")).await;
    let record = there.one(&shown);
    assert_eq!(
        (record.operation, record.outcome),
        (Operation::List, Outcome::NotPermitted)
    );
    // Nothing is there: that is no refusal.
    let _ = there.server.list_objects(&bob, list("e/")).await;
    assert_eq!(there.records.take(), []);

    let init = np::InitMultipartRequest {
        control: control(),
        namespace_id: ns(),
        name: "big".into(),
    };
    let init = there.server.init_multipart(&alice, init).await;
    there.one(&init);
    let part = np::PutPartHeader {
        control: control(),
        upload_id: init.unwrap().upload_id,
        part_number: 1,
    };
    let sent = there.server.put_part_buffered(&bob, part, vec![1]).await;
    assert_eq!(sent.as_ref().unwrap_err().code(), Code::NotFound);
    let record = there.one(&sent);
    assert_eq!(
        (record.operation, record.outcome),
        (Operation::UploadPart, Outcome::NotPermitted)
    );
}

/// It has no record, so it has no effect, whatever the rights are.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_must_be_recorded_first_and_cannot_be_is_not_carried_out() {
    let there = there();
    let old = there.put("k").await.unwrap();
    there.records.first(true);
    let (deleted, ()) = tokio::join!(there.delete(old), there.records.nobody_records());
    assert_eq!(deleted.unwrap_err().code(), Code::Unavailable);
    there.records.first(false);
    assert_eq!(there.get("k").await.unwrap().data, b"12345");
}

/// A token that does not hold is a refused request of the tenant whose certificate it is.
/// Another tenant's certificate is a security failure, and has no record here.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_that_does_not_hold_is_recorded() {
    let there = there();
    there.records.reads(false);
    let look = |by: TonicPrincipal| {
        let look = np::LookupByNameRequest {
            control: control(),
            namespace_id: ns(),
            name: "k".into(),
        };
        let server = &there.server;
        async move { server.lookup_by_name(&by, look).await }
    };
    let refused = look(by(Some(""))).await;
    let record = there.one(&refused);
    assert_eq!(refused.unwrap_err().code(), Code::Unauthenticated);
    assert_eq!(
        (record.operation, record.outcome, record.tenant),
        (Operation::Look, Outcome::NotPermitted, TENANT)
    );
    assert_eq!(&*record.who.principal, san(7));
    // One that cannot be judged now: nothing was done, so there is nothing that is not known.
    let put = np::PutObjectRequest {
        control: control(),
        namespace_id: ns(),
        name: "k".into(),
        data: vec![],
    };
    let later = there.server.put_object(&by(Some("later")), put).await;
    let record = there.one(&later);
    assert_eq!(
        (record.operation, record.outcome),
        (Operation::Write, Outcome::Unavailable)
    );
    // Without a certificate, outside of production.
    let plain = TonicPrincipal::new(String::new(), ConnectionId(1));
    let _ = there.put_as(&plain, "k").await;
    let records = there.records.take();
    assert_eq!(&*records[0].who.principal, "unauthenticated");
    let another = TonicPrincipal::new(san(8), ConnectionId(1));
    let refused = look(another).await.unwrap_err();
    assert_eq!(refused.code(), Code::PermissionDenied);
    assert_eq!(there.records.take(), []);
}

/// Who asks is in the record, and nobody can read it without the tenant's key.
#[tokio::test(flavor = "multi_thread")]
async fn the_identity_of_a_token_is_in_the_record_and_sealed() {
    let there = there();
    let look = np::LookupByNameRequest {
        control: control(),
        namespace_id: ns(),
        name: "k".into(),
    };
    let by = by(Some(ALICE));
    let looked = there.server.lookup_by_name(&by, look).await;
    let record = there.one(&looked);
    let sealed = record.who.identity.unwrap();
    assert_ne!(&*sealed, kiseki_gateway::recording::NO_KEY);
    assert!(!sealed.contains("alice"));
}

/// `I-T2`: what is too much for this second is not carried out, and a mount is told by a reason of
/// its own that the server is there.
#[tokio::test(flavor = "multi_thread")]
async fn too_many_in_a_second_are_told_so() {
    let there = there();
    there.records.few(1, 0);
    // Who has the tenant's certificate and no token takes nothing from those who have one.
    for _ in 0..20 {
        let token = there.put_as(&by(Some("")), "b").await.unwrap_err();
        assert_eq!(token.code(), Code::Unauthenticated);
    }
    there.put("a").await.unwrap();
    let write = np::WriteRequest {
        control: control(),
        namespace_id: ns(),
        node: root(),
        ..Default::default()
    };
    there.records.take();
    let refused = [
        there.put("b").await.map(drop),
        there.server.write(&by(None), write).await.map(drop),
    ];
    for refused in refused {
        let why = refused.unwrap_err();
        assert_eq!((why.code(), why.message()), (Code::Unavailable, "ETOOMANY"));
    }
    let records = there.records.take();
    let is = |r: &Record| (r.operation, r.outcome, r.bytes);
    let is: Vec<_> = records.iter().map(is).collect();
    assert_eq!(is, [(Operation::Write, Outcome::OverQuota, 2)]);
    // They are told so, whatever is used up.
    let token = there.put_as(&by(Some("")), "b").await.unwrap_err();
    assert_eq!(token.code(), Code::Unauthenticated);
    let records = there.records.take();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].outcome, Outcome::NotPermitted);
    there.records.few(0, 0);
    assert_eq!(there.get("b").await.unwrap_err().code(), Code::NotFound);
}
