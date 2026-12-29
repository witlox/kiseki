#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Steps for people of a tenant who show tokens of its identity provider to a real
//! cluster (ADR-059 D3, `I-Acc1`), over both bindings of the native API.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{EcdsaKeyPair, KeyPair as _, ECDSA_P256_SHA256_FIXED_SIGNING};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use cucumber::{given, then, when};
use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_proto::native_contract::wire_tcp_framed::{
    decode_response_frame, encode_request_frame, WireStatus, VERB_SHOW_TOKEN,
};
use kiseki_proto::v1::native as np;
use kiseki_proto::v1::native::gateway_data_service_client::GatewayDataServiceClient;
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tonic::Code;

use super::client_mount::{
    certificate, in_memory, mount_showing, on_mount, when_program_writes_on, ClientMount, CONTENT,
};
use super::mtls_certs::{MtlsCerts, TenantClientCert};
use super::native_gateway::{ctrl, dial_node, ns_id};
use super::s3_keys::{
    admin, cluster, curl_in, identity_provider, policy, rights_file, set_rights, NODES, PROVIDER,
};
use crate::KisekiWorld;

mod kerberos;
mod nfs;
mod objects;
pub(super) mod records;
mod retention;
pub(super) use records::gaps_in_the_audit_log;

const COUNTS: Duration = Duration::from_secs(60);

/// The tenant's identity provider, as far as it signs.
pub struct Signer {
    pair: EcdsaKeyPair,
    /// The id of its key.
    id: String,
    issuer: String,
}

impl Signer {
    fn new() -> Self {
        Self::of(PROVIDER, "k")
    }

    fn of(issuer: &str, id: &str) -> Self {
        let pair = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING);
        Self {
            pair: pair.expect("a key"),
            id: id.into(),
            issuer: issuer.into(),
        }
    }

    fn key_set(&self) -> String {
        let point = self.pair.public_key().as_ref();
        let half = |bytes: &[u8]| URL_SAFE_NO_PAD.encode(bytes);
        let (x, y) = (half(&point[1..33]), half(&point[33..]));
        let id = &self.id;
        let key = json!({"kty": "EC", "crv": "P-256", "kid": id, "use": "sig", "x": x, "y": y});
        json!({"keys": [key]}).to_string()
    }

    /// A token that it issues now, for an hour.
    fn token(&self, subject: &str) -> String {
        self.token_that_says(subject, &json!({}))
    }

    /// As [`Self::token`], but with these claims.
    fn token_that_says(&self, subject: &str, instead: &serde_json::Value) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("a time");
        let now = now.as_secs();
        let part = |what: serde_json::Value| URL_SAFE_NO_PAD.encode(what.to_string());
        let header = part(json!({"alg": "ES256", "kid": self.id}));
        let mut claims = json!({
            "iss": self.issuer, "aud": "kiseki", "sub": subject, "iat": now, "exp": now + 3600,
        });
        for (claim, value) in instead.as_object().expect("claims") {
            claims[claim] = value.clone();
        }
        let claims = part(claims);
        let message = format!("{header}.{claims}");
        let signed = self.pair.sign(&SystemRandom::new(), message.as_bytes());
        let signature = URL_SAFE_NO_PAD.encode(signed.expect("signed").as_ref());
        format!("{message}.{signature}")
    }
}

/// The address at which a provider publishes its keys (`OpenID` Connect Discovery 1.0).
struct Address {
    issuer: String,
    /// The certificate authority that vouches for it.
    ca: tempfile::NamedTempFile,
    key_set: Arc<Mutex<String>>,
    /// How often somebody has asked for that.
    asked: Arc<AtomicUsize>,
}

impl Address {
    async fn open() -> Self {
        let made = rcgen::generate_simple_self_signed(["localhost".to_owned()]).expect("made");
        let key = rustls::pki_types::PrivateKeyDer::try_from(made.signing_key.serialize_der());
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("versions")
            .with_no_client_auth()
            .with_single_cert(vec![made.cert.der().clone()], key.expect("a key"))
            .expect("a certificate");
        let tls = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("localhost:0").await;
        let listener = listener.expect("bound");
        let port = listener.local_addr().expect("an address").port();
        let issuer = format!("https://localhost:{port}");
        let ca = rights_file(&made.cert.pem());
        let key_set = Arc::<Mutex<String>>::default();
        let about = json!({"issuer": issuer, "jwks_uri": format!("{issuer}/keys")}).to_string();
        let keys = Arc::clone(&key_set);
        let asked = Arc::<AtomicUsize>::default();
        let count = Arc::clone(&asked);
        tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.expect("accepted");
                let (tls, about, keys) = (tls.clone(), about.clone(), Arc::clone(&keys));
                let count = Arc::clone(&count);
                tokio::spawn(async move {
                    let Ok(mut conn) = tls.accept(tcp).await else {
                        return;
                    };
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        let Ok(byte) = conn.read_u8().await else {
                            return;
                        };
                        request.push(byte);
                    }
                    let body = if request.starts_with(b"GET /keys ") {
                        count.fetch_add(1, Ordering::SeqCst);
                        keys.lock().expect("the keys").clone()
                    } else {
                        about
                    };
                    let length = body.len();
                    let answer =
                        format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n{body}");
                    let _ = conn.write_all(answer.as_bytes()).await;
                    let _ = conn.shutdown().await;
                });
            }
        });
        Self {
            issuer,
            ca,
            key_set,
            asked,
        }
    }

    /// Publishes what `signer` signs with, and nothing else.
    fn publishes(&self, signer: &Signer) {
        *self.key_set.lock().expect("the keys") = signer.key_set();
    }
}

/// Who a scenario has shown.
#[derive(Default)]
pub struct People {
    provider: Option<Signer>,
    /// If its keys can be fetched.
    address: Option<Address>,
    alice: String,
    /// Where Alice's mount reads her token.
    file: Option<tempfile::NamedTempFile>,
    /// Where the mounts of [`HERS_AND_HIS`] read theirs.
    files: Vec<tempfile::NamedTempFile>,
    /// Where the tool has put their certificates for NFS.
    nfs: Vec<tempfile::TempDir>,
    /// The KDC of the provider's realm.
    kdc: Option<kerberos::Kdc>,
    /// Who of [`HERS_AND_HIS`] is logged in there.
    logins: Vec<kerberos::Login>,
    /// Her short-lived S3 keys, one from each node.
    s3: Vec<S3Session>,
    /// The bucket's list before Alice did anything to it.
    before: serde_json::Value,
    /// What clients have asked for, for the audit log to show.
    asked: records::Clients,
    /// When there was no room for records any more.
    full_ms: Option<u64>,
    /// What records took of each node's disk soon after that, and later.
    filled: [[u64; 3]; 2],
    /// What the receiver of the records has, as lines of JSON.
    received: String,
}

impl People {
    /// The authority that vouches for the provider's address, for `kiseki-admin`.
    pub(super) fn trusted(&self) -> Option<std::path::PathBuf> {
        let address = self.address.as_ref()?;
        Some(address.ca.path().to_owned())
    }
}

/// What somebody who asks for the bucket's object `k` is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Told {
    Served,
    Refused,
    /// They may not know whether it is there.
    NotThere,
    /// The token does not hold.
    WhoAreYou,
    /// The node cannot tell now.
    Later,
    /// Not as things are.
    NotSo,
    Other(i32),
}

impl From<Code> for Told {
    fn from(code: Code) -> Self {
        match code {
            Code::Ok => Self::Served,
            Code::PermissionDenied => Self::Refused,
            Code::NotFound => Self::NotThere,
            Code::Unauthenticated => Self::WhoAreYou,
            Code::Unavailable => Self::Later,
            Code::FailedPrecondition => Self::NotSo,
            other => Self::Other(other as i32),
        }
    }
}

impl From<WireStatus> for Told {
    fn from(status: WireStatus) -> Self {
        match status {
            WireStatus::Ok => Self::Served,
            WireStatus::PermissionDenied => Self::Refused,
            WireStatus::NotFound => Self::NotThere,
            WireStatus::Unauthenticated => Self::WhoAreYou,
            WireStatus::Unavailable => Self::Later,
            WireStatus::PreconditionFailed => Self::NotSo,
            other => Self::Other(other as i32),
        }
    }
}

/// The question for `k`: its attributes, which are for who may read it.
fn lookup(w: &KisekiWorld) -> (OrgId, np::PathLookupRequest) {
    let tenant = OrgId(w.s3_keys.keys[0].tenant.parse().expect("a UUID"));
    let root = np::Node {
        kind: np::NodeKind::Root.into(),
        id: vec![],
    };
    let namespace = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, w.s3_keys.bucket.as_bytes());
    let ask = np::PathLookupRequest {
        control: Some(ctrl(tenant, None, "")),
        namespace_id: Some(ns_id(NamespaceId(namespace))),
        parent: Some(root),
        name: "k".into(),
    };
    (tenant, ask)
}

/// What a client connects with, and what it says beside that.
#[derive(Clone, Copy)]
struct Client<'a> {
    admin: bool,
    token: Option<&'a str>,
}

impl Client<'_> {
    fn certificate(self, certs: &MtlsCerts, tenant: OrgId) -> TenantClientCert {
        let tenant = tenant.0.to_string();
        if self.admin {
            certs.mint_tenant_admin_cert(&tenant)
        } else {
            certs.mint_kiseki_tenant_cert(&tenant)
        }
    }
}

/// That request, with what `who` says beside their certificate.
fn shown<T>(who: Client<'_>, ask: T) -> tonic::Request<T> {
    let mut request = tonic::Request::new(ask);
    if let Some(token) = who.token {
        let bearer = format!("Bearer {token}").parse().expect("metadata");
        request.metadata_mut().insert("authorization", bearer);
    }
    request
}

async fn grpc(
    w: &KisekiWorld,
    node: u64,
    who: Client<'_>,
) -> GatewayDataServiceClient<tonic::transport::Channel> {
    let cluster = cluster(w);
    let cert = cluster.mtls_certs().expect("an mTLS cluster");
    let cert = who.certificate(cert, lookup(w).0);
    let channel = dial_node(cluster, node, &cert.cert_pem, &cert.key_pem).await;
    GatewayDataServiceClient::new(channel.expect("connected"))
}

async fn over_grpc(w: &KisekiWorld, node: u64, who: Client<'_>) -> Told {
    let ask = shown(who, lookup(w).1);
    let told = grpc(w, node, who).await.path_lookup(ask).await;
    told.map_or_else(|refused| refused.code().into(), |_| Told::Served)
}

/// An answer over framed TCP.
struct Framed {
    status: WireStatus,
    /// The answer without its content, if it is served.
    meta: Vec<u8>,
    bulk: Vec<u8>,
}

/// What the node answers to that frame, over a new connection.
async fn framed(
    w: &KisekiWorld,
    node: u64,
    who: Client<'_>,
    (verb, ask, bulk): (&str, &[u8], &[u8]),
) -> Framed {
    let cluster = cluster(w);
    let certs = cluster.mtls_certs().expect("an mTLS cluster");
    let cert = who.certificate(certs, lookup(w).0);
    let mut roots = rustls::RootCertStore::empty();
    for ca in rustls_pemfile::certs(&mut certs.ca_pem_text().as_bytes()) {
        roots.add(ca.expect("a certificate")).expect("a CA");
    }
    let chain = rustls_pemfile::certs(&mut cert.cert_pem.as_bytes())
        .collect::<Result<_, _>>()
        .expect("certificates");
    let key = rustls_pemfile::private_key(&mut cert.key_pem.as_bytes());
    let key = key.expect("PEM").expect("a key");
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_root_certificates(roots)
        .with_client_auth_cert(chain, key)
        .expect("a client certificate");
    let port = cluster.node(node).ports.native_tcp;
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await;
    let name = "localhost".try_into().expect("a name");
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config));
    // As `dial_node` does, for the same reason.
    let tls = tokio::spawn(tls.connect(name, tcp.expect("connected")));
    let mut tls = tls.await.expect("dialling panicked").expect("TLS");

    if let Some(token) = who.token {
        let shown = encode_request_frame(1, VERB_SHOW_TOKEN, &[], token.as_bytes());
        tls.write_all(&shown.expect("a frame")).await.expect("sent");
    }
    let asked = encode_request_frame(2, verb, ask, bulk);
    tls.write_all(&asked.expect("a frame")).await.expect("sent");
    loop {
        let len = tls.read_u32().await.expect("an answer");
        let mut body = vec![0; len as usize];
        tls.read_exact(&mut body).await.expect("an answer");
        let answer = decode_response_frame(&body).expect("a frame");
        if answer.request_id == 2 {
            return Framed {
                status: answer.status,
                meta: answer.meta.to_vec(),
                bulk: answer.bulk.to_vec(),
            };
        }
    }
}

async fn over_framed_tcp(w: &KisekiWorld, node: u64, who: Client<'_>) -> Told {
    let ask = postcard::to_allocvec(&lookup(w).1).expect("encoded");
    let answer = framed(w, node, who, ("path_lookup", &ask, &[])).await;
    answer.status.into()
}

/// Ask each node over both until each has answered `wanted` once.
async fn everywhere(w: &KisekiWorld, token: Option<&str>, wanted: Told, within: Duration) {
    everywhere_to(
        w,
        Client {
            admin: false,
            token,
        },
        wanted,
        within,
    )
    .await;
}

/// As [`everywhere`], whatever the client's certificate.
async fn everywhere_to(w: &KisekiWorld, who: Client<'_>, wanted: Told, within: Duration) {
    let until = Instant::now() + within;
    for node in NODES {
        loop {
            let told = [
                over_grpc(w, node, who).await,
                over_framed_tcp(w, node, who).await,
            ];
            if told == [wanted; 2] {
                break;
            }
            assert!(
                Instant::now() < until,
                "node {node}: {told:?}, not {wanted:?}"
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

/// Every node says that the token does not hold. A key that a node does not know could be
/// a new one, and it asks for those once in 5 s only. Whoever comes in between is told to
/// come again, which is no yes either.
async fn nobody_takes(w: &KisekiWorld, token: &str) {
    let who = Client {
        admin: false,
        token: Some(token),
    };
    let turned_away = async |node| {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let told = over_grpc(w, node, who).await;
            if told == Told::WhoAreYou {
                break;
            }
            let waits = told == Told::Later && Instant::now() < until;
            assert!(waits, "node {node}, over gRPC: {told:?}");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let told = over_framed_tcp(w, node, who).await;
        let no = matches!(told, Told::WhoAreYou | Told::Later);
        assert!(no, "node {node}, over framed TCP: {told:?}");
    };
    futures::future::join_all(NODES.map(turned_away)).await;
}

#[when("the tenant's identity provider vouches for Alice, whom the admin lets read there")]
async fn when_alice(w: &mut KisekiWorld) {
    let signer = Signer::new();
    enter_provider(w, &signer);
    alice_may_read(w, &signer);
    w.people.provider = Some(signer);
}

/// The tenant's admin enters it, with its key.
fn enter_provider(w: &mut KisekiWorld, signer: &Signer) {
    let file = rights_file(&signer.key_set());
    let keys = file.path().to_str().expect("a path");
    let set = ["set", PROVIDER, "--audience", "kiseki", "--keys", keys];
    identity_provider(w, &set);
}

/// The admin gives her and themselves that right, and nobody else.
fn alice_may_read(w: &mut KisekiWorld, signer: &Signer) {
    alice_may(w, signer, "pass,read,write,add");
}

/// `rights` on everything in the bucket, for Alice and for the admin.
fn alice_may(w: &mut KisekiWorld, signer: &Signer, rights: &str) {
    let alice = format!("identity:{}#alice", signer.issuer);
    they_may(w, &alice, rights);
    w.people.alice = signer.token("alice");
}

/// `who`, and the admin beside them, have these rights in all of the bucket.
fn they_may(w: &mut KisekiWorld, who: &str, rights: &str) {
    // The admin takes a right of their own, which the office does not give.
    let admin = format!(
        "identity:certificate#tenant%20{}%20admin%20CN=tenant-admin",
        w.s3_keys.keys[0].tenant
    );
    let mut entries = String::new();
    for who in [who, &admin] {
        let _ = writeln!(entries, "allow {who} {rights} this,files,directories");
    }
    set_rights(w, &entries);
}

#[when("the tenant's identity provider vouches for a team, whom the admin lets read there")]
async fn when_a_team(w: &mut KisekiWorld) {
    let signer = Signer::new();
    enter_provider(w, &signer);
    they_may(w, &format!("group:{PROVIDER}#team"), "pass,read");
    w.people.provider = Some(signer);
}

#[then("within 60 seconds every node serves whoever is in the team, and nobody else")]
async fn then_the_team(w: &mut KisekiWorld) {
    let provider = w.people.provider.as_ref().expect("a provider");
    let says = |who, groups: serde_json::Value| provider.token_that_says(who, &groups);
    for who in ["alice", "bob"] {
        let token = says(who, json!({"groups": ["others", "team"]}));
        everywhere(w, Some(&token), Told::Served, COUNTS).await;
        for node in NODES {
            let theirs = exchanged(w, node, &token).await.expect("a key");
            let object = the_object(w);
            let (id, secret) = (&*theirs.id, &*theirs.secret);
            let get = ("GET", &*object, None);
            let (status, body) = curl_in(w, node, Some((id, secret)), Some(&theirs.session), get);
            assert_eq!(
                status, 200,
                "node {node}: {who} reads as one of the team: {body}"
            );
            let told = theirs.told(w, node, ("PUT", &object, Some("theirs")));
            assert_eq!(told, (403, "AccessDenied".to_owned()), "node {node}: {who}");
        }
    }
    let others = [
        says("alice", json!({"groups": ["others"]})),
        says("team", json!({})),
        says("alice", json!({"groups": ["Team", "team "]})),
    ];
    for token in &others {
        everywhere(w, Some(token), Told::Refused, Duration::ZERO).await;
        for node in NODES {
            let theirs = exchanged(w, node, token).await.expect("a key");
            let told = theirs.told(w, node, ("GET", &the_object(w), None));
            assert_eq!(told, (403, "AccessDenied".to_owned()), "node {node}");
        }
    }
}

#[given("a 3-node mTLS kiseki cluster that may fetch keys from the tenant's identity provider")]
async fn given_a_cluster_that_fetches(w: &mut KisekiWorld) {
    let address = Address::open().await;
    let host = address.issuer.strip_prefix("https://").expect("https");
    let env = [
        ("KISEKI_IDP_FETCH_HOSTS", host.to_owned()),
        (
            "KISEKI_IDP_FETCH_CA",
            address.ca.path().display().to_string(),
        ),
    ];
    let env = env.map(|(k, v)| (k.to_owned(), v)).to_vec();
    let certs = Arc::new(MtlsCerts::generate(&NODES));
    let cluster = super::cluster_harness::ClusterHarness::start_mtls_with(3, certs, env).await;
    let cluster = Arc::new(tokio::sync::Mutex::new(cluster.expect("a cluster")));
    w.cluster.cluster_guard = Some(cluster.lock_owned().await);
    w.people.address = Some(address);
}

#[when("the tenant's admin has the keys of that provider fetched, and lets Alice read there")]
async fn when_alice_by_address(w: &mut KisekiWorld) {
    let address = w.people.address.as_ref().expect("a provider");
    let signer = Signer::of(&address.issuer, "first");
    address.publishes(&signer);
    let set = [
        "set",
        &signer.issuer,
        "--audience",
        "kiseki",
        "--fetch-keys",
    ];
    identity_provider(w, &set);
    alice_may_read(w, &signer);
    w.people.provider = Some(signer);
}

#[when("that provider signs with another key, and tells nobody")]
async fn when_another_key(w: &mut KisekiWorld) {
    let address = w.people.address.as_ref().expect("a provider");
    let signer = Signer::of(&address.issuer, "second");
    address.publishes(&signer);
    w.people.alice = signer.token("alice");
    w.people.provider = Some(signer);
}

/// Ask a node that does not lead the control plane until it has answered `wanted`. The
/// provider may have been asked less than a minute ago, and is not asked again then.
async fn a_follower(w: &KisekiWorld, token: &str, wanted: Told) {
    let leader = super::multi_node_admin::control_leader(cluster(w)).await;
    let node = NODES.into_iter().find(|node| *node != leader);
    let node = node.expect("a node that does not lead");
    let until = Instant::now() + Duration::from_secs(90);
    let token = Some(token);
    loop {
        let told = over_grpc(
            w,
            node,
            Client {
                admin: false,
                token,
            },
        )
        .await;
        if told == wanted {
            return;
        }
        let late = Instant::now() >= until;
        assert!(!late, "node {node}: {told:?}, not {wanted:?}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[then("a node that does not lead the control plane refuses a key that the provider does not have")]
async fn then_no_such_key(w: &mut KisekiWorld) {
    let address = w.people.address.as_ref().expect("a provider");
    let forged = Signer::of(&address.issuer, "made-up").token("alice");
    let before = address.asked.load(Ordering::SeqCst);
    a_follower(w, &forged, Told::WhoAreYou).await;
    // The leader fetches every hour by itself. As it has just done so, or was asked to, the
    // provider's next key can only come because somebody asks for it.
    let asked = address.asked.load(Ordering::SeqCst);
    assert!(asked > before, "nobody asked the provider for that key");
}

#[then(
    "within 90 seconds such a node serves Alice with what that key signs, and so does every node"
)]
async fn then_alice_again(w: &mut KisekiWorld) {
    // Before the leader is asked: the others would have the key from there.
    a_follower(w, &w.people.alice, Told::Served).await;
    everywhere(w, Some(&w.people.alice), Told::Served, COUNTS).await;
}

#[then("the cluster has that key, and the one before it counts no more")]
async fn then_one_key(w: &mut KisekiWorld) {
    let listed = identity_provider(w, &["list"]);
    assert_eq!(
        listed["providers"][0]["keys"],
        json!(["second"]),
        "{listed}"
    );
    let address = w.people.address.as_ref().expect("a provider");
    let old = Signer::of(&address.issuer, "first").token("alice");
    // The provider is asked for a key that nobody knows once a minute, and a node that
    // could not ask says so. So it is not served; why, some nodes may not know.
    let until = Instant::now() + COUNTS;
    let who = Client {
        admin: false,
        token: Some(&old),
    };
    for node in NODES {
        loop {
            let told = [
                over_grpc(w, node, who).await,
                over_framed_tcp(w, node, who).await,
            ];
            let no = |told: &Told| matches!(told, Told::WhoAreYou | Told::Later);
            if told.iter().all(no) {
                break;
            }
            assert!(Instant::now() < until, "node {node}: {told:?}");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

#[then("within 60 seconds every node serves Alice, over gRPC and over framed TCP")]
async fn then_alice(w: &mut KisekiWorld) {
    everywhere(w, Some(&w.people.alice), Told::Served, COUNTS).await;
}

#[then("no node serves Bob, or somebody who shows no token")]
async fn then_nobody_else(w: &mut KisekiWorld) {
    let provider = w.people.provider.as_ref().expect("a provider");
    let now = Duration::ZERO;
    everywhere(w, Some(&provider.token("bob")), Told::Refused, now).await;
    everywhere(w, None, Told::Refused, now).await;
}

#[then("no node takes a token that is forged, over, or for another service, tenant or issuer")]
async fn then_wrong_tokens(w: &mut KisekiWorld) {
    let provider = w.people.provider.as_ref().expect("a provider");
    // Another tenant has a provider that this one has not. Its people are nobody here.
    let theirs = Signer::of("https://login.other.example", "k");
    let file = rights_file(&theirs.key_set());
    let keys = file.path().to_str().expect("a path");
    let set = [
        "identity-provider",
        "set",
        &theirs.issuer,
        "--audience",
        "kiseki",
        "--keys",
        keys,
    ];
    admin(w, &uuid::Uuid::new_v4().to_string(), 1, &set).expect("entered");

    let wrong = [
        ("forged", Signer::new().token("alice")),
        (
            "over",
            provider.token_that_says("alice", &json!({"iat": 1, "exp": 3600})),
        ),
        (
            "for another service",
            provider.token_that_says("alice", &json!({"aud": "mail"})),
        ),
        ("of another tenant", theirs.token("alice")),
        (
            "of another issuer",
            provider.token_that_says("alice", &json!({"iss": theirs.issuer})),
        ),
        (
            "of an unknown issuer",
            Signer::of("https://login.else.example", "k").token("alice"),
        ),
    ];
    for (what, token) in &wrong {
        println!("a token {what}");
        nobody_takes(w, token).await;
    }
}

#[then("every node knows the tenant's admin by the certificate, and takes no token beside it")]
async fn then_the_admin(w: &mut KisekiWorld) {
    let now = Duration::ZERO;
    let admin = |token| Client { admin: true, token };
    everywhere_to(w, admin(None), Told::Served, now).await;
    everywhere_to(w, admin(Some(&w.people.alice)), Told::WhoAreYou, now).await;
}

/// A short-lived S3 key as the exchange gives it.
#[derive(Clone)]
pub struct S3Session {
    id: String,
    secret: String,
    session: String,
}

impl S3Session {
    /// The status that `node` answers a request with, and the code of an S3 error.
    fn told(
        &self,
        w: &KisekiWorld,
        node: u64,
        request: (&str, &str, Option<&str>),
    ) -> (u16, String) {
        let key = Some((&*self.id, &*self.secret));
        let (status, body) = curl_in(w, node, key, Some(&self.session), request);
        (status, code(&body))
    }
}

/// The code of the error in an answer in XML, if there is one.
fn code(body: &str) -> String {
    let code = body
        .split_once("<Code>")
        .and_then(|(_, rest)| rest.split_once('<'));
    code.map_or(String::new(), |(code, _)| code.to_owned())
}

/// `AssumeRoleWithWebIdentity` as the AWS tools send it. Else the status and the code.
fn exchange(w: &KisekiWorld, node: u64, token: &str) -> Result<S3Session, (u16, String)> {
    let tenant = &w.s3_keys.keys[0].tenant;
    let form = format!(
        "Action=AssumeRoleWithWebIdentity&Version=2011-06-15&RoleSessionName=job\
         &RoleArn=arn%3Akiseki%3Aiam%3A%3A{tenant}%3Arole%2Fidentity&WebIdentityToken={token}"
    );
    let (status, body) = curl_in(w, node, None, None, ("POST", "/", Some(&form)));
    if status != 200 {
        return Err((status, code(&body)));
    }
    let field = |name: &str| {
        let (_, rest) = body.split_once(&format!("<{name}>")).expect(name);
        let (text, _) = rest.split_once('<').expect(name);
        text.to_owned()
    };
    Ok(S3Session {
        id: field("AccessKeyId"),
        secret: field("SecretAccessKey"),
        session: field("SessionToken"),
    })
}

fn the_object(w: &KisekiWorld) -> String {
    format!("/{}/k", w.s3_keys.bucket)
}

/// Each node makes one, and each node takes them all: nothing about a key is stored.
#[then("within 60 seconds every node gives Alice an S3 key for her token, which every node serves")]
async fn then_s3_keys(w: &mut KisekiWorld) {
    let until = Instant::now() + COUNTS;
    for node in NODES {
        let key = loop {
            match exchange(w, node, &w.people.alice) {
                Ok(key) => break key,
                Err(told) => assert!(Instant::now() < until, "node {node}: {told:?}"),
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        w.people.s3.push(key);
    }
    let object = the_object(w);
    for (key, node) in w.people.s3.iter().flat_map(|key| NODES.map(|n| (key, n))) {
        loop {
            let told = key.told(w, node, ("GET", &object, None));
            if told.0 == 200 {
                break;
            }
            assert!(Instant::now() < until, "node {node}: {told:?}");
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

/// `exchange`, for as long as the node asks to try again.
async fn exchanged(w: &KisekiWorld, node: u64, token: &str) -> Result<S3Session, (u16, String)> {
    let until = Instant::now() + COUNTS;
    loop {
        match exchange(w, node, token) {
            Err((503, _)) if Instant::now() < until => {}
            told => return told,
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[then("Bob's S3 key does not open the object, nor Alice's without its session token")]
async fn then_no_other_key(w: &mut KisekiWorld) {
    let bob = w.people.provider.as_ref().expect("a provider").token("bob");
    let object = the_object(w);
    let get = ("GET", object.as_str(), None);
    let no = |status: u16, code: &str| (status, code.to_owned());
    for node in NODES {
        let bobs = exchanged(w, node, &bob).await.expect("vouched for");
        assert_eq!(bobs.told(w, node, get), no(403, "AccessDenied"));
        let alices = &w.people.s3[0];
        // Her key with his session.
        let mixed = S3Session {
            session: bobs.session,
            ..alices.clone()
        };
        assert_eq!(mixed.told(w, node, get), no(403, "InvalidToken"));
        let key = Some((&*alices.id, &*alices.secret));
        let (status, body) = curl_in(w, node, key, None, get);
        assert_eq!((status, code(&body)), no(403, "InvalidToken"));
        // A positive control beside them.
        assert_eq!(alices.told(w, node, get), no(200, ""));
        // And who is not of the provider gets none.
        let stranger = Signer::new().token("alice");
        let told = exchanged(w, node, &stranger).await.err();
        assert_eq!(told, Some(no(400, "InvalidIdentityToken")), "node {node}");
    }
}

/// The body arrives after the key was looked at, and it is looked at again then.
#[then("Alice stores an object with her S3 key on every node, and Bob does not with his")]
async fn then_alice_stores(w: &mut KisekiWorld) {
    let bob = w.people.provider.as_ref().expect("a provider").token("bob");
    for node in NODES {
        let new = format!("/{}/of-alice-{node}", w.s3_keys.bucket);
        let put = ("PUT", new.as_str(), Some("hers"));
        let bobs = exchanged(w, node, &bob).await.expect("vouched for");
        assert_eq!(bobs.told(w, node, put), (403, "AccessDenied".to_owned()));
        let hers = w.people.s3[0].told(w, node, put);
        assert_eq!(hers, (200, String::new()), "node {node}");
    }
}

#[then("within 60 seconds no node serves an S3 key of Alice's, or gives one for that token")]
async fn then_s3_keys_ended(w: &mut KisekiWorld) {
    let object = the_object(w);
    let until = Instant::now() + COUNTS;
    let ended = (403, "InvalidToken".to_owned());
    for (key, node) in w.people.s3.iter().flat_map(|key| NODES.map(|n| (key, n))) {
        loop {
            let told = key.told(w, node, ("GET", &object, None));
            if told == ended {
                break;
            }
            let late = Instant::now() >= until;
            assert!(!late, "node {node} says {told:?} to key {}", key.id);
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    for node in NODES {
        let told = exchanged(w, node, &w.people.alice).await.err();
        let refused = (400, "InvalidIdentityToken".to_owned());
        assert_eq!(told, Some(refused), "node {node}");
    }
}

#[when("the tenant's admin ends the sessions of that provider")]
async fn when_ended(w: &mut KisekiWorld) {
    identity_provider(w, &["end-sessions", PROVIDER]);
}

#[then(
    "within 60 seconds no node takes Alice's token, and every node takes one that is issued later"
)]
async fn then_ended(w: &mut KisekiWorld) {
    everywhere(w, Some(&w.people.alice), Told::WhoAreYou, COUNTS).await;
    // What was issued up to 5 s after that moment is ended with it.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let provider = w.people.provider.as_ref().expect("a provider");
    let later = provider.token("alice");
    everywhere(w, Some(&later), Told::Served, COUNTS).await;
}

/// How long a mount may go on with the token that its file had.
const READ_AGAIN: Duration = Duration::from_secs(12);

/// Give the bucket a policy with these statements, each of which gets what is in every
/// one here.
fn set_policy(w: &KisekiWorld, statements: serde_json::Value) -> Result<(), String> {
    let text = json!({"Version": "2012-10-17", "Statement": statements});
    let file = rights_file(&text.to_string());
    let path = file.path().to_str().expect("a path");
    policy(w, "set", Some(path)).map(drop)
}

#[when("the admin sets a policy for the bucket that denies Alice that object, and allows the rest")]
async fn when_policy_denies(w: &mut KisekiWorld) {
    let bucket = format!("arn:aws:s3:::{}", w.s3_keys.bucket);
    let alice = format!("identity/{PROVIDER}#alice");
    let statements = json!([
        {"Effect": "Allow", "Principal": "*", "Action": "s3:*",
         "Resource": [bucket.clone(), format!("{bucket}/*")]},
        {"Effect": "Deny", "Principal": {"Kiseki": alice},
         "Action": ["s3:GetObject", "s3:PutObject"], "Resource": format!("{bucket}/k")},
    ]);
    set_policy(w, statements).expect("set");
}

#[then("within 60 seconds Alice opens another object there, but not that one, over S3, the native API and a mount")]
async fn then_not_that_one(w: &mut KisekiWorld) {
    // She may not list what is there either, so she is not told that it is.
    everywhere(w, Some(&w.people.alice), Told::NotThere, COUNTS).await;
    let file = rights_file(&w.people.alice);
    let mount = mount_with(w, Some(file.path())).await;
    let path = mount.path().to_owned();
    for node in NODES {
        let hers = exchanged(w, node, &w.people.alice).await.expect("a key");
        let object = the_object(w);
        let told = hers.told(w, node, ("GET", &object, None));
        assert_eq!(told, (404, "NoSuchKey".to_owned()), "node {node}");
        let told = hers.told(w, node, ("PUT", &object, Some("hers")));
        assert_eq!(told, (403, "AccessDenied".to_owned()), "node {node}");
        let other = format!("{object}-of-{node}");
        for request in [("PUT", Some("hers")), ("GET", None)] {
            let told = hers.told(w, node, (request.0, &other, request.1));
            assert_eq!(told, (200, String::new()), "node {node}: {request:?}");
        }
        let there = path.join(format!("k-of-{node}"));
        let read = on_mount(move || std::fs::read(there)).await;
        assert_eq!(read.expect("the mount shows it"), b"hers");
    }
    let told = read_on(path.clone()).await;
    assert_eq!(told, Err(std::io::ErrorKind::NotFound));
    let told = on_mount(move || std::fs::write(path.join("k"), b"hers")).await;
    assert!(
        told.is_err(),
        "the mount took a write that the policy denies"
    );
}

#[when(
    "the tenant's identity provider vouches for Alice, whom the admin lets change the rights there"
)]
async fn when_alice_changes_rights(w: &mut KisekiWorld) {
    let signer = Signer::new();
    enter_provider(w, &signer);
    alice_may(w, &signer, "pass,read,rights");
    w.people.provider = Some(signer);
}

/// Everybody of the tenant may do everything, but for what `denied` says of Alice.
fn policy_text(w: &KisekiWorld, denied: Option<&str>) -> String {
    let bucket = format!("arn:aws:s3:::{}", w.s3_keys.bucket);
    let mut statements = vec![json!(
        {"Sid": "secret-label", "Effect": "Allow", "Principal": "*", "Action": "*",
         "Resource": [bucket.clone(), format!("{bucket}/*")]}
    )];
    if let Some(key) = denied {
        statements.push(json!(
            {"Effect": "Deny", "Principal": {"Kiseki": format!("identity/{PROVIDER}#alice")},
             "Action": "s3:GetObject", "Resource": format!("{bucket}/{key}")}
        ));
    }
    json!({"Version": "2012-10-17", "Statement": statements}).to_string()
}

/// An answer to a call about the policy, asked again while a node is not sure or has not
/// heard of the rights yet.
async fn about_policy(
    w: &KisekiWorld,
    node: u64,
    key: &S3Session,
    (method, body): (&str, Option<&str>),
    wanted: u16,
) -> String {
    let path = format!("/{}?policy=", w.s3_keys.bucket);
    let until = Instant::now() + COUNTS;
    loop {
        let pair = Some((&*key.id, &*key.secret));
        let (status, told) = curl_in(w, node, pair, Some(&key.session), (method, &path, body));
        if status == wanted {
            return told;
        }
        // Somebody who may not is never let in first.
        let final_no = wanted == 403 && status != 503;
        let late = Instant::now() >= until || final_no;
        assert!(!late, "node {node}: {method} {status} {told}, not {wanted}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[then(
    "within 60 seconds Alice sets, reads and removes the bucket's policy over S3, on every node"
)]
async fn then_alice_sets_policy(w: &mut KisekiWorld) {
    let text = policy_text(w, None);
    for node in NODES {
        let hers = exchanged(w, node, &w.people.alice).await.expect("a key");
        about_policy(w, node, &hers, ("PUT", Some(&text)), 204).await;
        for other in NODES {
            let shown = about_policy(w, other, &hers, ("GET", None), 200).await;
            assert!(shown.contains("secret-label"), "node {other}: {shown}");
        }
        about_policy(w, node, &hers, ("DELETE", None), 204).await;
        w.people.s3.push(hers.clone());
        for other in NODES {
            let none = about_policy(w, other, &hers, ("GET", None), 404).await;
            assert_eq!(code(&none), "NoSuchBucketPolicy", "node {other}");
        }
    }
}

#[then("Bob does none of it, and reads nothing of what it says")]
async fn then_bob_no_policy(w: &mut KisekiWorld) {
    let bob = w.people.provider.as_ref().expect("a provider").token("bob");
    let text = policy_text(w, None);
    // There is one to read, and to remove.
    let key = &w.people.s3[0];
    about_policy(w, 1, key, ("PUT", Some(&text)), 204).await;
    for node in NODES {
        about_policy(w, node, key, ("GET", None), 200).await;
        let bobs = exchanged(w, node, &bob).await.expect("vouched for");
        for request in [("GET", None), ("PUT", Some(&*text)), ("DELETE", None)] {
            let told = about_policy(w, node, &bobs, request, 403).await;
            assert_eq!(code(&told), "AccessDenied", "node {node}: {request:?}");
        }
    }
    let shown = policy(w, "show", None).expect("shown");
    assert!(shown.to_string().contains("secret-label"), "{shown}");
}

#[when("Alice sets a policy over S3 that denies her that object")]
async fn when_alice_denies_herself(w: &mut KisekiWorld) {
    w.people.before = super::s3_keys::rights(w);
    let leader = super::multi_node_admin::control_leader(cluster(w)).await;
    let node = NODES.into_iter().find(|node| *node != leader);
    let node = node.expect("a node that does not lead");
    let hers = exchanged(w, node, &w.people.alice).await.expect("a key");
    let text = policy_text(w, Some("k"));
    about_policy(w, node, &hers, ("PUT", Some(&text)), 204).await;
}

#[then("within 60 seconds no node serves Alice that object, over S3 and the native API")]
async fn then_no_node_serves(w: &mut KisekiWorld) {
    everywhere(w, Some(&w.people.alice), Told::NotThere, COUNTS).await;
    let object = the_object(w);
    for node in NODES {
        let hers = exchanged(w, node, &w.people.alice).await.expect("a key");
        let told = hers.told(w, node, ("GET", &object, None));
        assert_eq!(told, (404, "NoSuchKey".to_owned()), "node {node}");
    }
}

#[then("the admin finds that policy, and the list as it was")]
async fn then_admin_finds(w: &mut KisekiWorld) {
    let shown = policy(w, "show", None).expect("shown");
    assert!(shown.to_string().contains("secret-label"), "{shown}");
    assert_eq!(super::s3_keys::rights(w), w.people.before);
}

#[when("the admin sets a policy that lets every identity do everything")]
async fn when_policy_allows(w: &mut KisekiWorld) {
    let bucket = format!("arn:aws:s3:::{}", w.s3_keys.bucket);
    let statements = json!([
        {"Effect": "Allow", "Principal": {"Kiseki": "every"}, "Action": "*",
         "Resource": [bucket.clone(), format!("{bucket}/*")]},
    ]);
    set_policy(w, statements).expect("set");
}

#[then("within 60 seconds every node serves Alice that object again, and nobody serves it to Bob")]
async fn then_only_narrowed(w: &mut KisekiWorld) {
    everywhere(w, Some(&w.people.alice), Told::Served, COUNTS).await;
    let bob = w.people.provider.as_ref().expect("a provider").token("bob");
    everywhere(w, Some(&bob), Told::Refused, Duration::ZERO).await;
}

#[then(
    "a policy that is not understood is refused, and changes nothing until the policy is removed"
)]
async fn then_policy_removed(w: &mut KisekiWorld) {
    let before = policy(w, "show", None).expect("shown");
    let resource = format!("arn:aws:s3:::{}/*", w.s3_keys.bucket);
    let conditional = json!([
        {"Effect": "Deny", "Principal": "*", "Action": "s3:GetObject", "Resource": resource,
         "Condition": {"IpAddress": {"aws:SourceIp": "10.0.0.0/8"}}},
    ]);
    let refused = set_policy(w, conditional).expect_err("it is not understood");
    assert!(refused.contains("Condition"), "{refused}");
    assert!(before["policy"].is_object(), "{before}");
    assert_eq!(policy(w, "show", None).expect("shown"), before);
    policy(w, "remove", None).expect("removed");
    let after = policy(w, "show", None).expect("shown");
    assert!(after["policy"].is_null(), "{after}");
    everywhere(w, Some(&w.people.alice), Told::Served, COUNTS).await;
}

/// What a program is told that reads `k` on a mount.
async fn read_on(dir: std::path::PathBuf) -> Result<Vec<u8>, std::io::ErrorKind> {
    let read = on_mount(move || std::fs::read(dir.join("k"))).await;
    read.map_err(|e| e.kind())
}

/// The file of a mount has a new token, as the program that renews it would write it.
fn renew(file: &std::path::Path, token: &str) {
    let new = file.with_extension("new");
    std::fs::write(&new, token).expect("written");
    std::fs::rename(new, file).expect("renamed");
}

async fn mount_with(w: &KisekiWorld, token: Option<&std::path::Path>) -> ClientMount {
    let tenant = w.s3_keys.keys[0].tenant.parse().expect("a UUID");
    let mounted = mount_showing(w, 1, tenant, &w.s3_keys.bucket, token).await;
    mounted.unwrap_or_else(|why| panic!("no mount: {why}"))
}

#[then("a mount with Alice's token reads the object, and one with Bob's or with none does not")]
async fn then_mounts(w: &mut KisekiWorld) {
    let provider = w.people.provider.as_ref().expect("a provider");
    let bobs = rights_file(&provider.token("bob"));
    for token in [Some(bobs.path()), None] {
        let theirs = mount_with(w, token).await;
        let told = read_on(theirs.path()).await;
        assert_eq!(told, Err(std::io::ErrorKind::PermissionDenied), "{token:?}");
    }
    let forged = rights_file(&Signer::new().token("alice"));
    let tenant = w.s3_keys.keys[0].tenant.parse().expect("a UUID");
    let mounted = mount_showing(w, 1, tenant, &w.s3_keys.bucket, Some(forged.path())).await;
    let why = mounted
        .err()
        .expect("mounted with a token that does not hold");
    assert!(why.contains("the token is refused"), "{why}");

    let file = rights_file(&w.people.alice);
    let mount = mount_with(w, Some(file.path())).await;
    read_on(mount.path()).await.expect("Alice may read it");
    w.client_mounts = vec![mount];
    w.people.file = Some(file);
}

#[when("Bob's token is put in the file of Alice's mount")]
async fn when_bobs_token(w: &mut KisekiWorld) {
    let provider = w.people.provider.as_ref().expect("a provider");
    let file = w.people.file.as_ref().expect("a token file");
    renew(file.path(), &provider.token("bob"));
}

#[then("that mount goes on as Alice")]
async fn then_still_alice(w: &mut KisekiWorld) {
    tokio::time::sleep(READ_AGAIN).await;
    read_on(w.client_mounts[0].path())
        .await
        .expect("it is Alice's mount");
}

#[then("within 60 seconds the mount is refused, and goes on once its file has a new token")]
async fn then_goes_on(w: &mut KisekiWorld) {
    let until = Instant::now() + COUNTS;
    let dir = w.client_mounts[0].path();
    while read_on(dir.clone()).await != Err(std::io::ErrorKind::PermissionDenied) {
        assert!(Instant::now() < until, "the mount reads on");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // What was issued up to 5 s after the end is ended with it.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let provider = w.people.provider.as_ref().expect("a provider");
    let file = w.people.file.as_ref().expect("a token file");
    renew(file.path(), &provider.token("alice"));
    let until = Instant::now() + COUNTS;
    while let Err(told) = read_on(dir.clone()).await {
        assert!(Instant::now() < until, "still {told:?}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// How often this mount's client has what was written there in its memory.
async fn content_in_client(mount: &ClientMount) -> usize {
    let client = mount.process.id();
    let [found, _] = on_mount(move || in_memory(client, [CONTENT; 2])).await;
    found
}

#[when("a program has written what it has not synced there, and one on another mount of hers")]
async fn when_unsynced(w: &mut KisekiWorld) {
    let file = w.people.file.as_ref().expect("a token file");
    let other = mount_with(w, Some(file.path())).await;
    w.client_mounts.push(other);
    for _ in 0..w.client_mounts.len() {
        when_program_writes_on(w).await;
        // It writes on the first.
        w.client_mounts.rotate_left(1);
    }
}

#[when("the keys of that mount's tenant are destroyed")]
async fn when_shredded(w: &mut KisekiWorld) {
    for mount in &w.client_mounts {
        let had = content_in_client(mount).await;
        assert!(had > 0, "the search does not find what must be there");
    }
    let tenant = OrgId(w.s3_keys.keys[0].tenant.parse().expect("a UUID"));
    let keyserver = cluster(w).keyserver();
    let shredded = keyserver.shred_tenant_keys(tenant).await;
    shredded.expect("ShredTenantKeys");
}

/// A mount that hears nothing of it keeps the content for 300 s. The first one that asks
/// is told, and its node drops the tenant's key then: for the other one nobody has an
/// identity in that tenant any more. That the content is gone is not enough: it may be
/// gone for another reason.
#[then("within 90 seconds neither mount's client has what was written, and both say why")]
async fn then_wiped(w: &mut KisekiWorld) {
    let start = Instant::now();
    for mount in &mut w.client_mounts {
        loop {
            let has = content_in_client(mount).await;
            let said = mount.said();
            let ended = mount.process.try_wait().expect("the client's status");
            assert!(ended.is_none(), "the client ended: {ended:?}: {said}");
            if has == 0 && said.contains("its key is destroyed") {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(90),
                "I-CC12: a client that shows a token has the content {has} times, and said: {said}"
            );
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

/// Alice's mount, and then Bob's.
const HERS_AND_HIS: [(&str, u64); 2] = [("alice", 1), ("bob", 2)];

#[when("the tenant's identity provider vouches for people who may read what others make there")]
async fn when_people(w: &mut KisekiWorld) {
    let signer = Signer::new();
    enter_provider(w, &signer);
    let mut entries = "allow every read,list,pass this,files,directories\n".to_owned();
    for (who, _) in HERS_AND_HIS {
        let issuer = &signer.issuer;
        let _ = writeln!(
            entries,
            "allow identity:{issuer}#{who} add this,directories"
        );
    }
    set_rights(w, &entries);
    w.people.provider = Some(signer);
}

#[then("within 60 seconds Alice and Bob each have a mount of it, on a node of their own")]
async fn then_two_mounts(w: &mut KisekiWorld) {
    let provider = w.people.provider.as_ref().expect("a provider");
    let tenant = w.s3_keys.keys[0].tenant.parse().expect("a UUID");
    let tokens = HERS_AND_HIS.map(|(who, _)| rights_file(&provider.token(who)));
    let until = Instant::now() + COUNTS;
    let mut mounts = Vec::new();
    for ((who, node), token) in HERS_AND_HIS.iter().zip(&tokens) {
        let mount = loop {
            let mounted =
                mount_showing(w, *node, tenant, &w.s3_keys.bucket, Some(token.path())).await;
            match mounted {
                Ok(mount) => break mount,
                Err(why) => assert!(Instant::now() < until, "{who}: {why}"),
            }
        };
        while let Err(told) = read_on(mount.path()).await {
            assert!(Instant::now() < until, "{who}: {told:?}");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        mounts.push(mount);
    }
    w.client_mounts = mounts;
    w.people.files = tokens.into();
}

#[when("Alice makes a file there for herself, and one that she says nothing about")]
async fn when_two_files(w: &mut KisekiWorld) {
    use std::os::unix::fs::OpenOptionsExt as _;
    let dir = w.client_mounts[0].path();
    let made = on_mount(move || {
        for (name, mode) in [("first", 0o600), ("second", 0o644)] {
            let mut options = std::fs::OpenOptions::new();
            let options = options.write(true).create_new(true).mode(mode);
            let mut file = options.open(dir.join(name))?;
            std::io::Write::write_all(&mut file, name.as_bytes())?;
            file.sync_all()?;
        }
        Ok::<_, std::io::Error>(())
    });
    made.await.expect("made");
}

/// What `ls -l` says of a file: its mode, and whether it is of whoever mounted.
type Shown = (u32, bool);

/// What whoever has mount `at` is shown of a file, and what they read in it.
async fn seen_on(
    w: &KisekiWorld,
    at: usize,
    name: &'static str,
) -> (Shown, Result<Vec<u8>, std::io::ErrorKind>) {
    use std::os::unix::fs::MetadataExt as _;
    let path = w.client_mounts[at].path().join(name);
    let seen = on_mount(move || {
        let me = std::fs::metadata("/proc/self").expect("this process").uid();
        let there = std::fs::metadata(&path).expect("shown to whoever may list");
        let owner = there.uid();
        assert!(owner == me || owner == 65_534, "{name} is of {owner}");
        let read = std::fs::read(&path).map_err(|e| e.kind());
        ((there.mode() & 0o777, owner == me), read)
    });
    seen.await
}

/// Bob opens `open` and not `shut`, wherever he asks.
async fn bob_opens(w: &KisekiWorld, open: (&'static str, u32), shut: (&'static str, u32)) {
    let read = Ok(open.0.as_bytes().to_vec());
    assert_eq!(seen_on(w, 1, open.0).await, ((open.1, false), read));
    let refused = Err(std::io::ErrorKind::PermissionDenied);
    assert_eq!(seen_on(w, 1, shut.0).await, ((shut.1, false), refused));

    let token = w.people.provider.as_ref().expect("a provider").token("bob");
    for node in NODES {
        let bobs = exchanged(w, node, &token).await.expect("vouched for");
        for (name, wanted) in [(open.0, 200), (shut.0, 403)] {
            let object = format!("/{}/{name}", w.s3_keys.bucket);
            // An S3 read may be 5 s behind.
            let until = Instant::now() + Duration::from_secs(15);
            loop {
                let (status, _) = bobs.told(w, node, ("GET", &object, None));
                if status == wanted {
                    break;
                }
                let late = Instant::now() >= until;
                assert!(!late, "node {node}: {name}: {status}, not {wanted}");
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
    }
}

#[then("Bob is shown whose they are, and opens only the second, on his mount and over S3")]
async fn then_bob_opens_the_second(w: &mut KisekiWorld) {
    let ((mode, hers), read) = seen_on(w, 0, "first").await;
    assert_eq!((mode, hers, read), (0o600, true, Ok(b"first".to_vec())));
    bob_opens(w, ("second", 0o644), ("first", 0o600)).await;
}

async fn chmod(
    w: &KisekiWorld,
    at: usize,
    name: &str,
    mode: u32,
) -> Result<(), std::io::ErrorKind> {
    use std::os::unix::fs::PermissionsExt as _;
    let path = w.client_mounts[at].path().join(name);
    let mode = std::fs::Permissions::from_mode(mode);
    let set = on_mount(move || std::fs::set_permissions(path, mode));
    set.await.map_err(|e| e.kind())
}

#[when("Alice opens the first to everybody by its mode, and closes the second")]
async fn when_modes(w: &mut KisekiWorld) {
    chmod(w, 0, "first", 0o644).await.expect("hers");
    chmod(w, 0, "second", 0o600).await.expect("hers");
}

#[when("she renames both and back, and writes them anew, on her mount and over S3")]
async fn when_written_anew(w: &mut KisekiWorld) {
    let token = w.people.provider.as_ref().expect("a provider");
    let hers = exchanged(w, 3, &token.token("alice"))
        .await
        .expect("vouched for");
    for name in ["first", "second"] {
        let dir = w.client_mounts[0].path();
        let done = on_mount(move || {
            std::fs::rename(dir.join(name), dir.join("elsewhere"))?;
            std::fs::rename(dir.join("elsewhere"), dir.join(name))?;
            let mut file = std::fs::File::create(dir.join(name))?;
            std::io::Write::write_all(&mut file, name.as_bytes())?;
            file.sync_all()
        });
        done.await.expect("hers");
        let object = format!("/{}/{name}", w.s3_keys.bucket);
        let told = hers.told(w, 3, ("PUT", &object, Some(name)));
        assert_eq!(told, (200, String::new()), "{name}");
    }
}

#[then("Bob opens only the first, on his mount and over S3, and changes the mode of neither")]
async fn then_bob_opens_the_first(w: &mut KisekiWorld) {
    bob_opens(w, ("first", 0o644), ("second", 0o600)).await;
    for name in ["first", "second"] {
        let told = chmod(w, 1, name, 0o666).await;
        assert_eq!(told, Err(std::io::ErrorKind::PermissionDenied), "{name}");
    }
    bob_opens(w, ("first", 0o644), ("second", 0o600)).await;
}

/// `kiseki-client rights <args>` with the token in `file`, at a node that nobody has a
/// mount on.
async fn rights_tool(w: &KisekiWorld, file: &std::path::Path, args: &[&str]) -> String {
    let tenant = w.s3_keys.keys[0].tenant.parse().expect("a UUID");
    let (_dir, [ca, cert, key]) = certificate(w, tenant);
    let client = super::multi_node_admin::find_kiseki_client().expect("kiseki-client");
    let port = cluster(w).node(3).ports.native_tcp;
    let mut command = std::process::Command::new(client);
    command
        .arg("rights")
        .args(args)
        .args(["--endpoint", &format!("kiseki://127.0.0.1:{port}")])
        .args(["--namespace", &w.s3_keys.bucket, "--token-file"])
        .arg(file)
        .args(["--ca", &ca, "--cert", &cert, "--key", &key]);
    let out = on_mount(move || command.output()).await.expect("it runs");
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "kiseki-client rights {args:?}: {why}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[when("Alice gives the first to Bob, with the client's tool")]
async fn when_given_away(w: &mut KisekiWorld) {
    let hers = w.people.files[0].path();
    let shown = rights_tool(w, hers, &["show", "first"]).await;
    let says = format!("// mode 0644\n// owner alice of {PROVIDER}\n");
    assert!(shown.starts_with(&says), "{shown}");
    let bob = format!("identity:{PROVIDER}#bob");
    rights_tool(w, hers, &["owner", "first", &bob]).await;
}

#[then("it is his on both mounts, and he closes it to her")]
async fn then_his(w: &mut KisekiWorld) {
    let content = || Ok(b"first".to_vec());
    assert_eq!(seen_on(w, 0, "first").await, ((0o644, false), content()));
    assert_eq!(seen_on(w, 1, "first").await, ((0o644, true), content()));
    chmod(w, 1, "first", 0o600).await.expect("his");
    let refused = Err(std::io::ErrorKind::PermissionDenied);
    assert_eq!(seen_on(w, 0, "first").await, ((0o600, false), refused));
    assert_eq!(seen_on(w, 1, "first").await, ((0o600, true), content()));
}
