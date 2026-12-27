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
