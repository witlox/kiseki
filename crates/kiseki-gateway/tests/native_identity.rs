//! @lemma I-Acc1, I-Acc3. The native API takes whoever shows a token for whom the token
//! says, over gRPC and over framed TCP, and a wrong token for a mistake. ADR-059 D3.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/lists.rs"]
mod lists;

use kiseki_common::ids::CompositionId;
use kiseki_common::rights::{Right, Who, CERTIFICATE_ISSUER};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_control::control_audit::{AuditPhase, ControlAuditAction, ControlAuditRecorder};
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::native::grpc::TonicPrincipal;
use kiseki_gateway::native::shown::Shown;
use kiseki_gateway::native::signing_keys::SigningKeys;
use kiseki_gateway::native::tcp_framed::connection::serve_connection;
use kiseki_gateway::native::tcp_framed::TcpFramedPrincipal;
use kiseki_gateway::native::ServerImpl;
use kiseki_proto::native_contract::wire_tcp_framed::{
    decode_response_frame, encode_request_frame, WireStatus, VERB_SHOW_TOKEN,
};
use kiseki_proto::native_contract::ConnectionId;
use kiseki_proto::v1::native as np;
use lists::{entry, makes, person, who, write, Cluster, Kept, ALL_OF_IT, NS, TENANT};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream};
use tonic::Code;

struct There {
    _cluster: Cluster,
    server: Arc<ServerImpl>,
    refused: prometheus::IntCounter,
    file: CompositionId,
}

/// An audit log that takes every record.
struct Taken;

#[tonic::async_trait]
impl ControlAuditRecorder for Taken {
    async fn commit(
        &self,
        _: &str,
        _: &ControlAuditAction,
        _: &AuditPhase,
    ) -> Result<(), tonic::Status> {
        Ok(())
    }
}

/// Alice's file `f`, which she and Carol may read, by Carol's certificate, and nobody else.
async fn there() -> There {
    there_where(&["alice"]).await
}

/// The same, where each of `makers` may read all and make things.
async fn there_where(makers: &[&str]) -> There {
    let cluster = Cluster::new();
    let carol = Who::Identity {
        issuer: CERTIFICATE_ISSUER.into(),
        subject: format!("tenant {} admin CN=carol", TENANT.0),
    };
    let mut list: Vec<_> = makers.iter().map(|who| makes(who)).collect();
    for right in [Right::Pass, Right::Read] {
        list.extend(makers.iter().map(|m| entry(who(m), right, ALL_OF_IT)));
        list.push(entry(carol.clone(), right, ALL_OF_IT));
    }
    let gw: Arc<InMemoryGateway> = Arc::new(cluster.live(&Kept::stored(list)));
    gw.set_rights_records(Arc::new(Taken));
    let file = write(&gw, &person("alice"), "f", None).await.unwrap();
    lists::list_of(&gw, "f", Some(file)).await;
    let key = SystemMasterKey::new([0; 32], KeyEpoch(1));
    let keys = Arc::new(SigningKeys::new(&key, 60_000));
    let refused = prometheus::IntCounter::new("refused", "refused").unwrap();
    let server = ServerImpl::new(gw as _, keys).with_tokens_refused_counter(refused.clone());
    There {
        _cluster: cluster,
        server: Arc::new(server),
        refused,
        file,
    }
}

fn san() -> String {
    format!("spiffe://kiseki/tenant/{}", TENANT.0)
}

fn showing(token: &str) -> Shown {
    let mut shown = Shown::default();
    shown.show(token.as_bytes());
    shown
}

/// The certificate of the tenant's admin.
fn admins() -> Shown {
    admins_until(2100)
}

/// As [`admins`], valid until that year begins.
fn admins_until(year: i32) -> Shown {
    let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
    let uri = rcgen::SanType::URI(san().try_into().unwrap());
    params.subject_alt_names = vec![uri];
    let name = &mut params.distinguished_name;
    name.push(rcgen::DnType::CommonName, "carol");
    name.push(rcgen::DnType::OrganizationalUnitName, "tenant-admin");
    params.not_after = rcgen::date_time_ymd(year, 1, 1);
    let key = rcgen::KeyPair::generate().unwrap();
    Shown::by(params.self_signed(&key).unwrap().der())
}

/// Of the same request every time.
#[allow(clippy::unnecessary_wraps)] // As the field is.
fn control() -> Option<np::ControlFields> {
    Some(np::ControlFields {
        tenant_id: Some(kiseki_proto::v1::OrgId {
            value: TENANT.0.to_string(),
        }),
        idempotency_key: vec![1; 8],
        ..Default::default()
    })
}

#[allow(clippy::unnecessary_wraps)] // As the field is.
fn namespace() -> Option<kiseki_proto::v1::NamespaceId> {
    let value = NS.0.to_string();
    Some(kiseki_proto::v1::NamespaceId { value })
}

impl There {
    fn getattr(&self) -> np::GetattrRequest {
        np::GetattrRequest {
            control: control(),
            namespace_id: namespace(),
            node: Some(np::Node {
                kind: np::NodeKind::File.into(),
                id: self.file.0.as_bytes().to_vec(),
            }),
        }
    }

    async fn asked_by(&self, shown: Shown) -> Result<(), Code> {
        let principal = TonicPrincipal::new(san(), ConnectionId(1)).showing(shown);
        let told = self.server.getattr(&principal, self.getattr()).await;
        told.map(|_| ()).map_err(|e| e.code())
    }
}

#[tokio::test]
async fn a_token_or_an_admins_certificate_says_who_asks() {
    let there = there().await;
    for reader in [showing("person:alice"), admins()] {
        assert_eq!(there.asked_by(reader).await, Ok(()));
    }
    for other in [showing("person:bob"), Shown::default()] {
        let told = there.asked_by(other.clone()).await;
        assert_eq!(told, Err(Code::PermissionDenied), "{other:?}");
    }
    assert_eq!(there.refused.get(), 0);
}

/// Not even what anybody may do: whoever shows a wrong token has made a mistake.
#[tokio::test]
async fn a_token_that_does_not_hold_is_not_taken_for_none() {
    let there = there().await;
    for wrong in ["", "made up"] {
        let told = there.asked_by(showing(wrong)).await;
        assert_eq!(told, Err(Code::Unauthenticated), "{wrong}");
    }
    assert_eq!(there.refused.get(), 2);
    let told = there.asked_by(showing("later")).await;
    assert_eq!(told, Err(Code::Unavailable), "the token may be good");
    assert_eq!(there.refused.get(), 2);
}

/// @lemma I-L16. A client may choose the key of a request as it likes, and another one's
/// too: what somebody else made is no answer to it.
#[tokio::test]
async fn a_request_is_repeated_by_its_maker_only() {
    let there = there_where(&["alice", "bob"]).await;
    for (who, wanted) in [
        ("alice", Ok(())),
        ("bob", Err(Code::AlreadyExists)),
        ("alice", Ok(())),
    ] {
        let principal = TonicPrincipal::new(san(), ConnectionId(1));
        let principal = principal.showing(showing(&format!("person:{who}")));
        let kind = np::NodeKind::Root.into();
        let parent = Some(np::Node { kind, id: vec![] });
        let mkdir = np::MkdirRequest {
            control: control(),
            namespace_id: namespace(),
            parent: parent.clone(),
            name: "d".into(),
            ..np::MkdirRequest::default()
        };
        let made = there.server.mkdir(&principal, mkdir).await;
        assert_eq!(made.map(drop).map_err(|e| e.code()), wanted, "{who}");
        let symlink = np::SymlinkRequest {
            control: control(),
            namespace_id: namespace(),
            parent,
            name: "l".into(),
            target: "d".into(),
        };
        let made = there.server.symlink(&principal, symlink).await;
        assert_eq!(made.map(drop).map_err(|e| e.code()), wanted, "{who}");
    }
}

/// @lemma I-Acc7. A mount shows whose a file is and sets its mode by the rights list, and
/// the mode decides for others at once.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_mode_is_shown_and_set_by_the_rights_list() {
    let there = there_where(&["alice", "bob"]).await;
    let by = |who: &str| {
        let principal = TonicPrincipal::new(san(), ConnectionId(1));
        principal.showing(showing(&format!("person:{who}")))
    };
    let create = |name: &str, permissions| np::CreateRequest {
        control: control(),
        namespace_id: namespace(),
        parent: Some(np::Node {
            kind: np::NodeKind::Root.into(),
            id: vec![],
        }),
        name: name.into(),
        mode: np::CreateMode::Open.into(),
        permissions,
        ..Default::default()
    };
    let made = |who: &str, name: &str, permissions| {
        let (by, request) = (by(who), create(name, permissions));
        let server = Arc::clone(&there.server);
        async move { server.create(&by, request).await.unwrap().attr.unwrap() }
    };
    let look = |who: &str, node: &Option<np::Node>| {
        let (by, node, server) = (by(who), node.clone(), Arc::clone(&there.server));
        async move {
            let request = np::GetattrRequest {
                control: control(),
                namespace_id: namespace(),
                node,
            };
            let told = server.getattr(&by, request).await;
            told.map(|told| told.attr.unwrap()).map_err(|e| e.code())
        }
    };
    let chmod = |who: &str, node: &Option<np::Node>, mode| {
        let (by, node, server) = (by(who), node.clone(), Arc::clone(&there.server));
        async move {
            let request = np::SetattrRequest {
                control: control(),
                namespace_id: namespace(),
                node,
                update: Some(np::AttrUpdate {
                    mode: Some(mode),
                    ..Default::default()
                }),
            };
            let told = server.setattr(&by, request).await;
            told.map(|told| told.attr.unwrap()).map_err(|e| e.code())
        }
    };

    // Closed as it is made. Bob made none of it and is told nothing about it.
    let closed = made("alice", "closed", Some(0o600)).await;
    assert_eq!(closed.mode & 0o777, 0o600);
    assert_eq!(closed.owner(), np::Belongs::ToRequester);
    assert!(look("bob", &closed.node).await.is_err());

    // Whom the list lets read it is shown that it is somebody else's.
    let open = made("alice", "open", None).await;
    let bobs = look("bob", &open.node).await.unwrap();
    assert_eq!(bobs.owner(), np::Belongs::ToAnother);
    assert_eq!(
        chmod("bob", &open.node, 0o777).await,
        Err(Code::PermissionDenied)
    );

    // Its group, which neither of them is in.
    assert_eq!(bobs.group(), np::Belongs::Unspecified);
    let team = kiseki_proto::v1::NamedByIssuer {
        issuer: "https://login.example".into(),
        name: "team".into(),
    };
    let request = np::SetFileRightsRequest {
        control: control(),
        namespace_id: namespace(),
        node: open.node.clone(),
        to: Some(np::set_file_rights_request::To::Group(team)),
    };
    let set = there.server.set_file_rights(&by("alice"), request).await;
    set.unwrap();
    let bobs = look("bob", &open.node).await.unwrap();
    assert_eq!(bobs.group(), np::Belongs::ToAnother);

    let now = chmod("alice", &open.node, 0o600).await.unwrap();
    assert_eq!(now.mode & 0o777, 0o600);
    assert!(look("bob", &open.node).await.is_err());
    let now = chmod("alice", &open.node, 0o644).await.unwrap();
    assert_eq!(now.mode & 0o777, 0o644);
    let bobs = look("bob", &open.node).await.unwrap();
    assert_eq!(bobs.mode & 0o777, 0o644);

    // Alice gives it away and closes the door behind her. The same request again is told that
    // it was made, and nothing of what is there now.
    let give = np::SetFileRightsRequest {
        control: control(),
        namespace_id: namespace(),
        node: closed.node.clone(),
        to: Some(np::set_file_rights_request::To::Owner(
            kiseki_proto::v1::NamedByIssuer {
                issuer: "https://login.example".into(),
                name: "bob".into(),
            },
        )),
    };
    let told = there
        .server
        .set_file_rights(&by("alice"), give.clone())
        .await;
    assert!(told.unwrap().attr.is_some());
    assert!(look("alice", &closed.node).await.is_err());
    let told = there.server.set_file_rights(&by("alice"), give).await;
    assert_eq!(told.unwrap().attr, None);
}

#[tokio::test]
async fn an_admins_certificate_and_a_token_are_not_shown_together() {
    let there = there().await;
    let mut both = admins();
    both.show(b"person:alice");
    assert_eq!(there.asked_by(both).await, Err(Code::Unauthenticated));
}

/// A connection stays open when the time of its certificate is over, and neither the
/// office nor a token beside it goes on with it.
#[tokio::test]
async fn a_certificate_that_has_expired_opens_nothing() {
    let there = there().await;
    let mut old = admins_until(2020);
    assert_eq!(
        there.asked_by(old.clone()).await,
        Err(Code::Unauthenticated)
    );
    old.show(b"person:alice");
    assert_eq!(there.asked_by(old).await, Err(Code::Unauthenticated));
    assert_eq!(there.refused.get(), 0, "no token was looked at");
}

struct Connection(DuplexStream);

impl Connection {
    async fn send(&mut self, id: u64, verb: &str, meta: &[u8], bulk: &[u8]) {
        let frame = encode_request_frame(id, verb, meta, bulk).unwrap();
        self.0.write_all(&frame).await.unwrap();
    }

    /// The answers to so many frames, in the order in which these were sent.
    async fn answers(&mut self, n: usize) -> Vec<WireStatus> {
        let mut answers = Vec::new();
        for _ in 0..n {
            let len = self.0.read_u32().await.unwrap();
            let mut body = vec![0; len as usize];
            self.0.read_exact(&mut body).await.unwrap();
            let answer = decode_response_frame(&body).unwrap();
            answers.push((answer.request_id, answer.status));
        }
        answers.sort_by_key(|(id, _)| *id);
        answers.into_iter().map(|(_, status)| status).collect()
    }
}

/// All frames are sent before any answer is read: each request goes by the token that was
/// shown last before it.
#[tokio::test]
async fn a_connection_shows_a_token_for_what_comes_after_it() {
    let there = there().await;
    let (client, server) = tokio::io::duplex(1 << 16);
    let principal = TcpFramedPrincipal::new(san(), ConnectionId(1));
    tokio::spawn(serve_connection(
        server,
        Arc::clone(&there.server),
        principal,
    ));
    let mut client = Connection(client);
    let getattr = postcard::to_allocvec(&there.getattr()).unwrap();
    let mut id = 0;
    let tokens = [
        None,
        Some("person:alice"),
        Some("made up"),
        Some("person:bob"),
    ];
    for token in tokens.into_iter().chain([Some("person:alice")]) {
        if let Some(token) = token {
            id += 1;
            let token = token.as_bytes();
            client.send(id, VERB_SHOW_TOKEN, &[], token).await;
        }
        id += 1;
        client.send(id, "getattr", &getattr, &[]).await;
    }
    let (ok, no, wrong) = (
        WireStatus::Ok,
        WireStatus::PermissionDenied,
        WireStatus::Unauthenticated,
    );
    let expected = [no, ok, ok, ok, wrong, ok, no, ok, ok];
    assert_eq!(client.answers(expected.len()).await, expected);
}
