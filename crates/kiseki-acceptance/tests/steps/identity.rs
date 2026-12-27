#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Steps for people of a tenant who show tokens of its identity provider to a real
//! cluster (ADR-059 D3, `I-Acc1`), over both bindings of the native API.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{EcdsaKeyPair, KeyPair as _, ECDSA_P256_SHA256_FIXED_SIGNING};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use cucumber::{then, when};
use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_proto::native_contract::wire_tcp_framed::{
    decode_response_frame, encode_request_frame, WireStatus, VERB_SHOW_TOKEN,
};
use kiseki_proto::v1::native as np;
use kiseki_proto::v1::native::gateway_data_service_client::GatewayDataServiceClient;
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tonic::Code;

use super::mtls_certs::{MtlsCerts, TenantClientCert};
use super::native_gateway::{ctrl, dial_node, ns_id};
use super::s3_keys::{cluster, identity_provider, rights_file, set_rights, NODES, PROVIDER};
use crate::KisekiWorld;

const COUNTS: Duration = Duration::from_secs(60);

/// The tenant's identity provider, as far as it signs.
pub struct Signer(EcdsaKeyPair);

impl Signer {
    fn new() -> Self {
        Self(EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).expect("a key"))
    }

    fn key_set(&self) -> String {
        let point = self.0.public_key().as_ref();
        let half = |bytes: &[u8]| URL_SAFE_NO_PAD.encode(bytes);
        let (x, y) = (half(&point[1..33]), half(&point[33..]));
        let key = json!({"kty": "EC", "crv": "P-256", "kid": "k", "use": "sig", "x": x, "y": y});
        json!({"keys": [key]}).to_string()
    }

    /// A token that it issues now, for an hour.
    fn token(&self, subject: &str) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("a time");
        let now = now.as_secs();
        let part = |what: serde_json::Value| URL_SAFE_NO_PAD.encode(what.to_string());
        let header = part(json!({"alg": "ES256", "kid": "k"}));
        let claims = part(json!({
            "iss": PROVIDER, "aud": "kiseki", "sub": subject, "iat": now, "exp": now + 3600,
        }));
        let message = format!("{header}.{claims}");
        let signed = self.0.sign(&SystemRandom::new(), message.as_bytes());
        let signature = URL_SAFE_NO_PAD.encode(signed.expect("signed").as_ref());
        format!("{message}.{signature}")
    }
}

/// Who a scenario has shown.
#[derive(Default)]
pub struct People {
    provider: Option<Signer>,
    alice: String,
}

/// What somebody who asks for the bucket's object `k` is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Told {
    Served,
    Refused,
    /// The token does not hold.
    WhoAreYou,
    Other(i32),
}

impl From<Code> for Told {
    fn from(code: Code) -> Self {
        match code {
            Code::Ok => Self::Served,
            Code::PermissionDenied => Self::Refused,
            Code::Unauthenticated => Self::WhoAreYou,
            other => Self::Other(other as i32),
        }
    }
}

impl From<WireStatus> for Told {
    fn from(status: WireStatus) -> Self {
        match status {
            WireStatus::Ok => Self::Served,
            WireStatus::PermissionDenied => Self::Refused,
            WireStatus::Unauthenticated => Self::WhoAreYou,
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

async fn over_grpc(w: &KisekiWorld, node: u64, who: Client<'_>) -> Told {
    let (tenant, ask) = lookup(w);
    let cluster = cluster(w);
    let cert = cluster.mtls_certs().expect("an mTLS cluster");
    let cert = who.certificate(cert, tenant);
    let channel = dial_node(cluster, node, &cert.cert_pem, &cert.key_pem).await;
    let mut request = tonic::Request::new(ask);
    if let Some(token) = who.token {
        let bearer = format!("Bearer {token}").parse().expect("metadata");
        request.metadata_mut().insert("authorization", bearer);
    }
    let mut client = GatewayDataServiceClient::new(channel.expect("connected"));
    let told = client.path_lookup(request).await;
    told.map_or_else(|refused| refused.code().into(), |_| Told::Served)
}

async fn over_framed_tcp(w: &KisekiWorld, node: u64, who: Client<'_>) -> Told {
    let (tenant, ask) = lookup(w);
    let cluster = cluster(w);
    let certs = cluster.mtls_certs().expect("an mTLS cluster");
    let cert = who.certificate(certs, tenant);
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
    let mut tls = tls
        .connect(name, tcp.expect("connected"))
        .await
        .expect("TLS");

    let ask = postcard::to_allocvec(&ask).expect("encoded");
    if let Some(token) = who.token {
        let shown = encode_request_frame(1, VERB_SHOW_TOKEN, &[], token.as_bytes());
        tls.write_all(&shown.expect("a frame")).await.expect("sent");
    }
    let asked = encode_request_frame(2, "path_lookup", &ask, &[]);
    tls.write_all(&asked.expect("a frame")).await.expect("sent");
    loop {
        let len = tls.read_u32().await.expect("an answer");
        let mut body = vec![0; len as usize];
        tls.read_exact(&mut body).await.expect("an answer");
        let answer = decode_response_frame(&body).expect("a frame");
        if answer.request_id == 2 {
            return answer.status.into();
        }
    }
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

#[when("the tenant's identity provider vouches for Alice, whom the admin lets read there")]
async fn when_alice(w: &mut KisekiWorld) {
    let signer = Signer::new();
    let file = rights_file(&signer.key_set());
    let keys = file.path().to_str().expect("a path");
    let set = ["set", PROVIDER, "--audience", "kiseki", "--keys", keys];
    identity_provider(w, &set);
    // The admin takes a right of their own, which the office does not give.
    let admin = format!(
        "certificate#tenant%20{}%20admin%20CN=tenant-admin",
        w.s3_keys.keys[0].tenant
    );
    let mut entries = String::new();
    for who in [format!("{PROVIDER}#alice"), admin] {
        let _ = writeln!(
            entries,
            "allow identity:{who} pass,read this,files,directories"
        );
    }
    set_rights(w, &entries);
    w.people.alice = signer.token("alice");
    w.people.provider = Some(signer);
}

#[then("within 60 seconds every node serves Alice, over gRPC and over framed TCP")]
async fn then_alice(w: &mut KisekiWorld) {
    everywhere(w, Some(&w.people.alice), Told::Served, COUNTS).await;
}

#[then("no node serves Bob, or somebody who shows no token, or one of another issuer")]
async fn then_nobody_else(w: &mut KisekiWorld) {
    let provider = w.people.provider.as_ref().expect("a provider");
    let now = Duration::ZERO;
    everywhere(w, Some(&provider.token("bob")), Told::Refused, now).await;
    everywhere(w, None, Told::Refused, now).await;
    let forged = Signer::new().token("alice");
    everywhere(w, Some(&forged), Told::WhoAreYou, now).await;
}

#[then("every node knows the tenant's admin by the certificate, and takes no token beside it")]
async fn then_the_admin(w: &mut KisekiWorld) {
    let now = Duration::ZERO;
    let admin = |token| Client { admin: true, token };
    everywhere_to(w, admin(None), Told::Served, now).await;
    everywhere_to(w, admin(Some(&w.people.alice)), Told::WhoAreYou, now).await;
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
