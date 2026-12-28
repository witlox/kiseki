//! The client's calls about read pins (`I-V4`, ADR-060): what the server's gateway is asked,
//! and what the caller gets of its answers.
#![cfg(feature = "native")]
#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use kiseki_client::native_remote::NativeRemoteGateway;
use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_common::rights::Requester;
use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::native::tcp_framed::connection::serve_connection;
use kiseki_gateway::native::tcp_framed::TcpFramedPrincipal;
use kiseki_gateway::native::{ServerImpl, SigningKeys};
use kiseki_gateway::ops::{
    ByPin, GatewayOps, ListedObject, MadePin, ObjectAttributes, ObjectRef, ReadRequest,
    ReadResponse, WriteRequest, WriteResponse,
};
use kiseki_proto::native_contract::ConnectionId;
use uuid::Uuid;

const TENANT: OrgId = OrgId(Uuid::from_u128(7));
const NS: NamespaceId = NamespaceId(Uuid::from_u128(5));
const PIN: Uuid = Uuid::from_u128(0xF1);
const OBJECT: CompositionId = CompositionId(Uuid::from_u128(0xB1));
const FILE: CompositionId = CompositionId(Uuid::from_u128(0xC1));
const BY: ByPin = ByPin {
    namespace: NS,
    pin: PIN,
};
const CONTENT: &[u8] = b"0123456789";

/// Says what it was asked, and fails with what it is told to.
#[derive(Default)]
struct Asked {
    said: Mutex<Vec<String>>,
    fails: Mutex<Option<GatewayError>>,
}

impl Asked {
    fn note(&self, who: &Requester, what: String) -> Result<(), GatewayError> {
        assert_eq!(who.tenant(), TENANT);
        self.said.lock().unwrap().push(what);
        self.fails.lock().unwrap().take().map_or(Ok(()), Err)
    }
}

#[async_trait::async_trait]
impl GatewayOps for Asked {
    async fn read(&self, _: ReadRequest) -> Result<ReadResponse, GatewayError> {
        unreachable!()
    }
    async fn write(&self, _: WriteRequest) -> Result<WriteResponse, GatewayError> {
        unreachable!()
    }
    async fn make_pin(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        ttl_ms: Option<u64>,
    ) -> Result<MadePin, GatewayError> {
        self.note(who, format!("make {} {ttl_ms:?}", namespace.0.as_u128()))?;
        // It is told how long is left when the answer leaves.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        Ok(MadePin {
            id: PIN,
            left_ms: 1000,
        })
    }
    async fn release_pin(&self, who: &Requester, by: ByPin) -> Result<(), GatewayError> {
        assert_eq!(by, BY);
        self.note(who, "release".into())
    }
    async fn read_pinned(
        &self,
        who: &Requester,
        by: ByPin,
        which: ObjectRef<'_>,
        (offset, length): (u64, u64),
    ) -> Result<(CompositionId, ReadResponse), GatewayError> {
        assert_eq!(by, BY);
        self.note(who, format!("read {which:?}"))?;
        let from = usize::try_from(offset).unwrap().min(CONTENT.len());
        let length = usize::try_from(length).unwrap_or(usize::MAX);
        let to = from.saturating_add(length).min(CONTENT.len());
        let read = ReadResponse {
            data: CONTENT[from..to].to_vec(),
            content_type: Some("text/plain".into()),
            ..ReadResponse::default()
        };
        Ok((OBJECT, read))
    }
    async fn attributes_pinned(
        &self,
        who: &Requester,
        by: ByPin,
        which: ObjectRef<'_>,
    ) -> Result<(CompositionId, ObjectAttributes), GatewayError> {
        assert_eq!(by, BY);
        self.note(who, format!("look {which:?}"))?;
        let attributes = ObjectAttributes {
            size: 10,
            content_type: None,
            written_ms: Some(99),
        };
        Ok((OBJECT, attributes))
    }
    async fn list_pinned(
        &self,
        who: &Requester,
        by: ByPin,
        prefix: &str,
    ) -> Result<Vec<ListedObject>, GatewayError> {
        assert_eq!(by, BY);
        self.note(who, format!("list {prefix}"))?;
        Ok(vec![ListedObject {
            key: "a/1".into(),
            file: FILE,
            object: OBJECT,
            size: 10,
            written_ms: 99,
        }])
    }
}

async fn connected() -> (Arc<Asked>, NativeRemoteGateway) {
    let asked = Arc::new(Asked::default());
    let key = SystemMasterKey::new([0; 32], KeyEpoch(1));
    let signing = Arc::new(SigningKeys::new(&key, 60_000));
    let server = Arc::new(ServerImpl::new(Arc::clone(&asked) as _, signing));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let principal = TcpFramedPrincipal::new("", ConnectionId(1));
            tokio::spawn(serve_connection(stream, Arc::clone(&server), principal));
        }
    });
    let client = NativeRemoteGateway::connect_plaintext(addr, 1).await;
    (asked, client.unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_server_is_asked_for_what_the_caller_wants() {
    let (asked, client) = connected().await;
    let who = &Requester::unidentified(TENANT);

    let made = client.make_pin(who, NS, Some(7)).await.unwrap();
    assert_eq!(made.id, PIN);
    // What the answer may have been on its way for is not counted on.
    assert!((1..=950).contains(&made.left_ms), "{}", made.left_ms);
    client.make_pin(who, NS, None).await.unwrap();

    let named = ObjectRef::Name("a/1");
    for (part, content, eof) in [
        ((0, u64::MAX), CONTENT, true),
        ((2, 3), b"234", false),
        ((8, 100), b"89", true),
        ((3, 0), b"", false),
        ((10, 5), b"", true),
    ] {
        let read = client.read_pinned(who, BY, named, part).await.unwrap();
        assert_eq!((read.0, read.1.data.as_slice()), (OBJECT, content));
        assert_eq!(read.1.eof, eof, "{part:?}");
        assert_eq!(read.1.content_type.as_deref(), Some("text/plain"));
    }
    let by_id = ObjectRef::Id(OBJECT);
    let told = client.attributes_pinned(who, BY, by_id).await.unwrap();
    assert_eq!((told.0, told.1.size), (OBJECT, 10));
    assert_eq!((told.1.content_type, told.1.written_ms), (None, Some(99)));

    let listed = client.list_pinned(who, BY, "a/").await.unwrap();
    assert_eq!(listed.len(), 1);
    let there = &listed[0];
    assert_eq!((there.key.as_str(), there.size), ("a/1", 10));
    assert_eq!((there.file, there.object), (FILE, OBJECT));
    assert_eq!(there.written_ms, 99);
    client.release_pin(who, BY).await.unwrap();

    let read = format!("read {named:?}");
    let look = format!("look {by_id:?}");
    let mut want = vec!["make 5 Some(7)", "make 5 None"];
    want.extend([read.as_str(); 5]);
    want.extend([look.as_str(), "list a/", "release"]);
    assert_eq!(*asked.said.lock().unwrap(), want);
}

/// The caller can tell a pin that is over from a node that cannot answer by it: the first
/// needs another pin, the second another node.
#[tokio::test(flavor = "multi_thread")]
async fn the_caller_learns_why_not() {
    use GatewayError as E;
    let (asked, client) = connected().await;
    let who = &Requester::unidentified(TENANT);
    let why = || "why".to_owned();
    for error in [
        E::PreconditionFailed(why()),
        E::ServiceUnavailable(why()),
        E::NotFound(why()),
        E::InsufficientStorage(why()),
        E::AccessDenied,
        E::InvalidArgument(why()),
        E::OperationNotSupported(why()),
    ] {
        let want = std::mem::discriminant(&error);
        *asked.fails.lock().unwrap() = Some(error);
        let named = ObjectRef::Name("a");
        let got = client.read_pinned(who, BY, named, (0, 1)).await;
        let got = got.unwrap_err();
        assert_eq!(std::mem::discriminant(&got), want, "{got}");
    }
}

/// Nobody knows whether the pin was made; if so it ends by its time.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_goes_away_is_unavailable() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let client = NativeRemoteGateway::connect_plaintext(addr, 1).await;
    let client = client.unwrap();
    drop(listener.accept().await.unwrap());
    drop(listener);
    let who = Requester::unidentified(TENANT);
    let made = client.make_pin(&who, NS, None).await.unwrap_err();
    assert!(
        matches!(made, GatewayError::ServiceUnavailable(_)),
        "{made}"
    );
}
