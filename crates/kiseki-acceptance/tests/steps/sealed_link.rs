//! `I-NG25`, `I-NG26`, ADR-056: sealed content over a connection without TLS, with
//! `kiseki-client get`, a hand-made client, and real servers.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cucumber::{given, then, when};
use kiseki_client::native::{TcpFramedClient, TcpFramedClientError};
use kiseki_proto::attestation::{Answer, CxiAttestationEnvelope, Head, Ticket};
use kiseki_proto::native_contract::wire_tcp_framed::WireStatus;
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::native as np;
use rcgen::SigningKey as _;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpSocket, TcpStream};

use super::client_keys::{self, is_whole, parts, until, NAME, NODES};
use super::gateway::metric_value;
use super::multi_node::{cluster, scrape_metrics};
use super::multi_node_admin::audit_events_on_node_once;
use crate::KisekiWorld;

const THROTTLED: &str = "kiseki_native_cxi_attestation_throttled_total";
const REFUSED: &str = "kiseki_native_sealed_link_refused_total";
/// How many in a row may fail, if nothing else is set.
const FAILURES: usize = 10;
const HERE: &str = "127.0.0.1";
const OTHER_HOST: &str = "127.0.0.2";

/// What one tenant's client has to prove who it is.
struct Who {
    name: String,
    chain: Vec<Vec<u8>>,
    key: rcgen::KeyPair,
    tls: Arc<rustls::ClientConfig>,
}

fn who(w: &KisekiWorld, tenant: uuid::Uuid) -> Who {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let cert = certs.mint_kiseki_tenant_cert(&tenant.to_string());
    let (chain, key) = (cert.cert_pem.as_bytes(), cert.key_pem.as_bytes());
    let ca = certs.ca_pem_text();
    let tls = kiseki_transport::TlsConfig::client_config(ca.as_bytes(), chain, key);
    let mut pem = chain;
    let der = rustls_pemfile::certs(&mut pem).map(|der| der.expect("DER").to_vec());
    Who {
        name: cert.san_uri,
        chain: der.collect(),
        key: rcgen::KeyPair::from_pem(&cert.key_pem).expect("a key"),
        tls: Arc::new(tls.expect("a TLS configuration").0),
    }
}

impl Who {
    /// The object's keys, with a ticket for the rest.
    async fn keys(&self, w: &KisekiWorld, node: u64) -> np::ReadSealedKeysResponse {
        let tenant = w.bounded.tenant.to_string();
        let bucket = w.bounded.bucket.as_bytes();
        let namespace = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, bucket);
        let asked = np::ReadSealedRequest {
            control: Some(np::ControlFields {
                tenant_id: Some(pb::OrgId { value: tenant }),
                idempotency_key: uuid::Uuid::new_v4().as_bytes().to_vec(),
                ..Default::default()
            }),
            namespace_id: Some(pb::NamespaceId {
                value: namespace.to_string(),
            }),
            key: Some(np::read_sealed_request::Key::Name(NAME.to_owned())),
            from: 0,
        };
        let at = (HERE, cluster(w).node(node).ports.native_tcp);
        let name = rustls::pki_types::ServerName::try_from("localhost").expect("a name");
        let client = TcpFramedClient::connect_tls(at, name, Arc::clone(&self.tls)).await;
        let asked = postcard::to_allocvec(&asked).expect("postcard");
        let client = client.expect("the native port");
        // As a client does, that is told to come again.
        for _ in 0..30 {
            let answer = client.call_ok("read_sealed_keys", asked.clone(), Vec::new());
            match answer.await {
                Err(TcpFramedClientError::ServerError {
                    status: WireStatus::Unavailable,
                    ..
                }) => tokio::time::sleep(Duration::from_secs(1)).await,
                answer => {
                    let answer = answer.expect("the keys");
                    return postcard::from_bytes(&answer.0).expect("postcard");
                }
            }
        }
        panic!("no keys within 30 s");
    }

    fn envelope(&self, nonce: Ticket) -> CxiAttestationEnvelope {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let issued_at_ms = u64::try_from(now.as_millis()).unwrap();
        let signed = CxiAttestationEnvelope::signed(&self.name, issued_at_ms, &nonce);
        CxiAttestationEnvelope {
            cert_chain_der: self.chain.clone(),
            canonical_san: self.name.clone(),
            issued_at_ms,
            nonce,
            signature: self.key.sign(&signed).expect("a signature"),
        }
    }
}

fn ticket(answer: &np::ReadSealedKeysResponse) -> Ticket {
    answer.ticket.as_slice().try_into().expect("a ticket")
}

/// What the link at `to` says to the first message of a client at the address `from`.
async fn says(from: &str, to: &str, first: &[u8]) -> (TcpStream, Option<Answer>) {
    let socket = TcpSocket::new_v4().expect("a socket");
    let from = format!("{from}:0").parse().unwrap();
    socket.bind(from).expect("a local address");
    let link = socket.connect(to.parse().expect("an address")).await;
    let mut link = link.expect("the sealed link");
    link.write_all(first).await.expect("sent");
    let answer = tokio::time::timeout(Duration::from_secs(10), link.read_u8()).await;
    let answer = Answer::of(answer.expect("in time").expect("an answer"));
    (link, answer)
}

/// A counter of `node` for one reason.
async fn count(w: &KisekiWorld, node: u64, name: &str, reason: &str) -> u64 {
    let said = scrape_metrics(cluster(w).node(node)).await;
    let label = format!("{name}{{reason=\"{reason}\"}}");
    let found = said.lines().find(|line| line.starts_with(&label));
    found.map_or(0, |line| metric_value(line, name))
}

#[given("both admins allow its clients to have keys")]
async fn given_allowed(w: &mut KisekiWorld) {
    client_keys::allow(w);
    for node in NODES {
        until(w, node, &["--decrypt-here"], is_whole).await;
    }
}

#[then("a client gets the object over the sealed link of every node")]
async fn then_over_the_link(w: &mut KisekiWorld) {
    for node in NODES {
        until(w, node, &["--decrypt-here", "--sealed-link"], is_whole).await;
    }
}

#[then("a ticket gets sealed content once, and nothing for another tenant")]
async fn then_once(w: &mut KisekiWorld) {
    let ours = who(w, w.bounded.tenant);
    let keys = ours.keys(w, 2).await;

    // Another tenant of the cluster has seen the ticket.
    let other = who(w, uuid::Uuid::new_v4()).envelope(ticket(&keys)).write();
    let (_, said) = says(HERE, &keys.address, &other).await;
    assert_eq!(said, Some(Answer::Refused));
    let reason = "TICKET_OF_ANOTHER_TENANT";
    let is_it = |event: &serde_json::Value| {
        let text = event.to_string();
        text.contains(reason) && text.contains("sealed-link")
    };
    let node = cluster(w).node(2);
    let events = audit_events_on_node_once(node, |events| events.iter().any(is_it)).await;
    assert!(events.iter().any(is_it), "{events:#?}");

    // A ticket is good for 10 s, and the log may have taken them.
    let keys = ours.keys(w, 2).await;
    let first = ours.envelope(ticket(&keys)).write();
    let (mut link, said) = says(HERE, &keys.address, &first).await;
    assert_eq!(said, Some(Answer::Taken));
    let mut seal_key = kiseki_crypto::aead::random_key().expect("a key");
    seal_key.copy_from_slice(&keys.seal_key);
    let plain = parts().concat();
    for (place, piece) in (0..).zip(&keys.pieces) {
        let mut sent = vec![0; piece.stored as usize];
        link.read_exact(&mut sent).await.expect("the piece");
        let seal = piece.seal.as_slice().try_into().expect("a seal");
        assert!(kiseki_crypto::aead::is_vouched(
            &seal_key, place, &sent, seal
        ));
        // Each has the length of its content, and none of it.
        let begins = usize::try_from(piece.piece.as_ref().unwrap().start).unwrap();
        let same = sent.iter().zip(&plain[begins..]).filter(|(a, b)| a == b);
        assert!(same.count() < sent.len() / 16, "not sealed");
    }
    drop(link);

    // Who listened on the way sends the same again.
    let before = count(w, 2, REFUSED, "unknown_ticket").await;
    let (_, said) = says(HERE, &keys.address, &first).await;
    assert_eq!(said, Some(Answer::Unknown));
    assert_eq!(count(w, 2, REFUSED, "unknown_ticket").await, before + 1);
}

#[when("one host shows a ticket with false signatures until it is not listened to any more")]
async fn when_false(w: &mut KisekiWorld) {
    let ours = who(w, w.bounded.tenant);
    let checked = count(w, 1, REFUSED, "signature").await;
    let parked = count(w, 1, THROTTLED, "source_cooldown").await;
    for n in 0..FAILURES + 3 {
        // A new ticket each time: one is good for 10 s, and machines can be slow.
        let keys = ours.keys(w, 1).await;
        let mut false_one = ours.envelope(ticket(&keys));
        // A good signature, of something else.
        false_one.signature = ours.key.sign(b"else").unwrap();
        let (_, said) = says(HERE, &keys.address, &false_one.write()).await;
        let refused = if n < FAILURES {
            Answer::Refused
        } else {
            Answer::NotNow
        };
        assert_eq!(said, Some(refused), "{n}");
    }
    let keys = ours.keys(w, 1).await;
    let (_, said) = says(HERE, &keys.address, &ours.envelope(ticket(&keys)).write()).await;
    assert_eq!(said, Some(Answer::NotNow));
    // The last ones cost no check.
    let all = checked + FAILURES as u64;
    assert_eq!(count(w, 1, REFUSED, "signature").await, all);
    assert_eq!(count(w, 1, THROTTLED, "source_cooldown").await, parked + 4);
}

#[then("the tenant's clients on other hosts are still served, and so is that host by another node")]
async fn then_others_are_served(w: &mut KisekiWorld) {
    let ours = who(w, w.bounded.tenant);
    let keys = ours.keys(w, 1).await;
    let first = ours.envelope(ticket(&keys)).write();
    let (_, said) = says(OTHER_HOST, &keys.address, &first).await;
    assert_eq!(said, Some(Answer::Taken));
    until(w, 2, &["--decrypt-here", "--sealed-link"], is_whole).await;
}

#[then("a first message that is too long is refused before it has come")]
async fn then_too_long(w: &mut KisekiWorld) {
    let ours = who(w, w.bounded.tenant);
    let keys = ours.keys(w, 3).await;
    let before = count(w, 3, THROTTLED, "oversize").await;
    let mut long = ours.envelope(ticket(&keys));
    long.cert_chain_der.push(vec![0; 9 << 10]);
    // Only its beginning is sent, and there is an answer.
    let (_, said) = says(HERE, &keys.address, &long.write()[..Head::LEN]).await;
    assert_eq!(said, Some(Answer::Refused));
    assert_eq!(count(w, 3, THROTTLED, "oversize").await, before + 1);
    let first = ours.envelope(ticket(&keys)).write();
    let (_, said) = says(HERE, &keys.address, &first).await;
    assert_eq!(said, Some(Answer::Taken));
}
