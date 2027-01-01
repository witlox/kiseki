//! `I-NG6c`, ADR-042 §10.1: in a bucket that the two admins opened for it, whoever may read an
//! object gets its pieces as they are stored, each with its key. Nobody else gets a key.
#![cfg(feature = "native")]
#![allow(clippy::unwrap_used)]

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;

#[path = "common/edge.rs"]
#[allow(dead_code)]
mod edge;
#[path = "common/hydrate.rs"]
#[allow(dead_code)]
mod hydrate;
#[path = "common/lists.rs"]
mod lists;

use edge::Records;
use kiseki_audit::operations::{Operation, Outcome, Surface};
use kiseki_common::ids::{ChunkId, CompositionId, NamespaceId, OrgId};
use kiseki_common::rights::Requester;
use kiseki_common::tenancy::{DedupPolicy, KeyEpoch, SERVER_ONLY};
use kiseki_crypto::aead::Aead;
use kiseki_crypto::compress::unpack;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_crypto::object_key::open_with_dek;
use kiseki_gateway::master_keys::MasterKeyRing;
use kiseki_gateway::mem_gateway::{ControlReadIndex, InMemoryGateway, StalenessTerms};
use kiseki_gateway::native::grpc::adapter::GrpcAdapter;
use kiseki_gateway::native::grpc::TonicPrincipal;
use kiseki_gateway::native::shown::Shown;
use kiseki_gateway::native::signing_keys::SigningKeys;
use kiseki_gateway::native::ServerImpl;
use kiseki_gateway::ops::{GatewayOps, ReadRequest, ReadSurface};
use kiseki_proto::native_contract::ConnectionId;
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::native as np;
use kiseki_proto::v1::native::gateway_data_service_server::GatewayDataService as _;
use lists::{Cluster, Kept, NS, TENANT};
use np::read_sealed_request::Key;
use tonic::{Code, Status};

/// A control plane that says whether clients get keys, if it can tell, and compresses what is
/// written.
#[derive(Default)]
struct Says {
    gives_keys: AtomicBool,
    cannot_tell: AtomicBool,
    /// It was asked what is so now, and whether keys are given not before that.
    was_confirmed: AtomicBool,
    was_asked_first: AtomicBool,
}

#[async_trait::async_trait]
impl ControlReadIndex for Says {
    async fn read_index(&self) -> Result<u64, String> {
        self.was_confirmed.store(true, SeqCst);
        Ok(0)
    }
    fn applied_index(&self) -> u64 {
        0
    }
    async fn staleness_terms(&self, _: NamespaceId, _: OrgId) -> StalenessTerms {
        // So each read asks anew what is so.
        StalenessTerms {
            preference_ms: Some(0),
            ..StalenessTerms::default()
        }
    }
    async fn compresses(&self, _: NamespaceId, _: OrgId) -> bool {
        true
    }
    async fn client_decrypts(&self, namespace: NamespaceId, tenant: OrgId) -> Option<bool> {
        if !self.was_confirmed.swap(false, SeqCst) {
            self.was_asked_first.store(true, SeqCst);
        }
        let is_open = self.gives_keys.load(SeqCst) && (namespace, tenant) == (NS, TENANT);
        (!self.cannot_tell.load(SeqCst)).then_some(is_open)
    }
}

struct There {
    _cluster: Cluster,
    rights: Arc<Kept>,
    gw: Arc<InMemoryGateway>,
    says: Arc<Says>,
    records: Records,
    server: ServerImpl,
}

/// Reads are not recorded.
fn there(dedup: DedupPolicy) -> There {
    let cluster = Cluster::new();
    let rights = Kept::stored(vec![lists::anybody_does_everything()]);
    let gw = Arc::new(cluster.live(&rights).with_dedup_policy(dedup));
    let says = Arc::new(Says::default());
    says.gives_keys.store(true, SeqCst);
    gw.set_control_read_index(Arc::clone(&says) as _);
    let keys = SigningKeys::new(&SystemMasterKey::new([0; 32], KeyEpoch(1)), 60_000);
    let records = Records::new();
    let server = ServerImpl::new(Arc::clone(&gw) as _, Arc::new(keys));
    There {
        _cluster: cluster,
        rights,
        gw,
        says,
        server: server.with_recording(Some(records.edge(Surface::Native))),
        records,
    }
}

impl There {
    async fn sealed(&self, ask: np::ReadSealedRequest) -> Result<np::ReadSealedResponse, Status> {
        self.server.read_sealed(&checked(), ask).await
    }
}

fn plain() -> TonicPrincipal {
    TonicPrincipal::new(
        format!("spiffe://kiseki/tenant/{}", TENANT.0),
        ConnectionId(1),
    )
}

/// Whose certificate was checked.
fn checked() -> TonicPrincipal {
    let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
    params.not_after = rcgen::date_time_ymd(4000, 1, 1);
    let key = rcgen::KeyPair::generate().unwrap();
    let certificate = params.self_signed(&key).unwrap();
    plain().showing(Shown::by(certificate.der()))
}

fn ask(key: Key, from: u64) -> np::ReadSealedRequest {
    np::ReadSealedRequest {
        control: Some(np::ControlFields {
            tenant_id: Some(pb::OrgId {
                value: TENANT.0.to_string(),
            }),
            idempotency_key: uuid::Uuid::new_v4().as_bytes().to_vec(),
            ..Default::default()
        }),
        namespace_id: Some(pb::NamespaceId {
            value: NS.0.to_string(),
        }),
        key: Some(key),
        from,
    }
}

fn by_id(id: CompositionId) -> Key {
    Key::CompositionId(pb::CompositionId {
        value: id.0.to_string(),
    })
}

fn named(name: &str) -> Key {
    Key::Name(name.into())
}

/// What a client makes of a piece, with nothing but the piece.
fn open(piece: &np::SealedPiece) -> Vec<u8> {
    let content = open_with_dek(
        &Aead::new(),
        &zeroize::Zeroizing::new(piece.dek.as_slice().try_into().unwrap()),
        &ChunkId(piece.chunk_id.as_slice().try_into().unwrap()),
        piece.nonce.as_slice().try_into().unwrap(),
        piece.tag.as_slice().try_into().unwrap(),
        &piece.ciphertext,
    );
    let content = content.unwrap();
    let len = usize::try_from(piece.length).unwrap();
    if piece.compressed {
        unpack(&content, len).unwrap()
    } else {
        assert_eq!(content.len(), len);
        content
    }
}

/// The pieces opened, one behind the other, and where the first begins.
fn opened(answer: &np::ReadSealedResponse) -> (u64, Vec<u8>) {
    let begins = answer.pieces.first().map_or(0, |first| first.start);
    let mut all = Vec::new();
    for piece in &answer.pieces {
        assert_eq!(piece.start, begins + all.len() as u64, "no gap");
        assert!(piece.length > 0);
        all.extend(open(piece));
    }
    (begins, all)
}

async fn upload(gw: &InMemoryGateway, name: &str, parts: &[Vec<u8>]) -> CompositionId {
    let who = Requester::unidentified(TENANT);
    let id = gw.start_multipart(&who, NS, name).await.unwrap();
    for (n, part) in (1..).zip(parts) {
        gw.upload_part(&id, n, part).await.unwrap();
    }
    gw.complete_multipart(&id, Some(name)).await.unwrap()
}

fn noise(len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    aws_lc_rs::rand::fill(&mut bytes).unwrap();
    bytes
}

/// Compressed pieces, others, and one without content, from any place, by name and by id. What
/// went out is on record, though reads are not.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_opens_what_it_may_read() {
    let there = there(DedupPolicy::TenantIsolated);
    let parts = [vec![b'a'; 100_000], noise(70_000), vec![], noise(5)];
    let whole = parts.concat();
    let id = upload(&there.gw, "parts", &parts).await;
    there.records.take();
    for (from, begins) in [
        (0, 0),
        (99_999, 0),
        (100_000, 100_000),
        (169_999, 100_000),
        (170_000, 170_000),
        (170_004, 170_000),
    ] {
        for key in [by_id(id), named("parts")] {
            let answer = there.sealed(ask(key, from)).await;
            let answer = answer.unwrap();
            assert_eq!(answer.size, whole.len() as u64);
            let content = (begins as u64, whole[begins..].to_vec());
            assert_eq!(opened(&answer), content, "from {from}");
            assert_eq!(answer.pieces[0].compressed, begins == 0);
            assert!(answer.etag.is_some());
            let [record] = &there.records.take()[..] else {
                panic!("one record of each")
            };
            let is = (record.operation, record.outcome, record.object);
            assert_eq!(is, (Operation::ReadSealed, Outcome::Done, Some(id)));
            assert_eq!(record.bytes, content.1.len() as u64);
        }
    }
    for from in [170_005, u64::MAX] {
        let answer = there.sealed(ask(by_id(id), from));
        let answer = answer.await.unwrap();
        assert_eq!((answer.size, answer.pieces.len()), (170_005, 0));
    }
    let empty = upload(&there.gw, "empty", &[vec![]]).await;
    let answer = there.sealed(ask(by_id(empty), 0));
    let answer = answer.await.unwrap();
    assert_eq!((answer.size, answer.pieces.len()), (0, 0));
}

/// B3, B5: the key is that of the epoch that the chunk was sealed under, and nothing that the
/// answer prints like has it.
#[tokio::test(flavor = "multi_thread")]
async fn a_piece_of_an_older_epoch_comes_with_its_own_key() {
    let there = there(DedupPolicy::TenantIsolated);
    let id = upload(&there.gw, "old", &[noise(50_000)]).await;
    let key = |byte, epoch| SystemMasterKey::new([byte; 32], KeyEpoch(epoch));
    let ring = MasterKeyRing::single(key(0, 1)).with(key(9, 2));
    there
        .gw
        .install_master_keys(ring.promote(KeyEpoch(2)).unwrap());
    let new = upload(&there.gw, "new", &[noise(50_000)]).await;
    for id in [id, new] {
        let answer = there.sealed(ask(by_id(id), 0));
        let answer = answer.await.unwrap();
        assert_eq!(opened(&answer).1.len(), 50_000);
        let printed = format!("{answer:?}");
        assert!(
            !printed.contains("dek") && printed.len() < 1000,
            "{printed}"
        );
    }
}

async fn refused(there: &There, by: &TonicPrincipal, id: CompositionId) -> Status {
    there.records.take();
    let answer = there.server.read_sealed(by, ask(by_id(id), 0)).await;
    answer.expect_err("no keys")
}

/// B1, B2, B3: not without the control plane's word, not over a connection that anybody may read,
/// and not where one chunk can be two tenants'. Each refusal is on record as one.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_gets_a_key_where_it_is_not_allowed() {
    let there = there(DedupPolicy::TenantIsolated);
    let id = upload(&there.gw, "parts", &[noise(10)]).await;
    let on_record = |there: &There| {
        let records = there.records.take();
        assert_eq!(records.len(), 1);
        let is = (records[0].operation, records[0].outcome, records[0].bytes);
        assert_eq!(is, (Operation::ReadSealed, Outcome::NotPermitted, 0));
    };
    let why = refused(&there, &plain(), id).await;
    assert_eq!(why.code(), Code::FailedPrecondition);
    assert!(why.message().contains("certificate"), "{why}");
    on_record(&there);

    // What was set a moment ago counts: the control plane is asked first, as for any read.
    there.says.was_confirmed.store(false, SeqCst);
    let read = ReadRequest {
        who: Requester::unidentified(TENANT),
        namespace_id: NS,
        composition_id: id,
        offset: 0,
        length: u64::MAX,
        surface: ReadSurface::Object,
    };
    assert!(there.gw.read_sealed(read, &|_| true).await.is_ok());
    assert!(!there.says.was_asked_first.load(SeqCst));

    there.says.cannot_tell.store(true, SeqCst);
    let why = refused(&there, &checked(), id).await;
    assert_eq!(why.code(), Code::Unavailable, "{why}");
    assert_eq!(there.records.take()[0].outcome, Outcome::Unavailable);
    there.says.cannot_tell.store(false, SeqCst);

    there.says.gives_keys.store(false, SeqCst);
    let why = refused(&there, &checked(), id).await;
    assert_eq!(why.code(), Code::FailedPrecondition);
    assert_eq!(why.message(), SERVER_ONLY);
    on_record(&there);

    let common = self::there(DedupPolicy::CrossTenant);
    let id = upload(&common.gw, "parts", &[noise(10)]).await;
    let why = refused(&common, &checked(), id).await;
    assert_eq!(why.message(), SERVER_ONLY);

    // A server of one node has no control plane.
    let cluster = Cluster::new();
    let gw = cluster.live(&there.rights);
    let gw = Arc::new(gw.with_dedup_policy(DedupPolicy::TenantIsolated));
    let id = upload(&gw, "parts", &[noise(10)]).await;
    let keys = || SigningKeys::new(&SystemMasterKey::new([0; 32], KeyEpoch(1)), 60_000);
    let alone = ServerImpl::new(Arc::clone(&gw) as _, Arc::new(keys()));
    let records = Records::new();
    let alone = alone.with_recording(Some(records.edge(Surface::Native)));
    let why = alone.read_sealed(&checked(), ask(by_id(id), 0)).await;
    assert_eq!(why.unwrap_err().message(), SERVER_ONLY);

    // No key goes out without a record.
    let silent = ServerImpl::new(Arc::clone(&there.gw) as _, Arc::new(keys()));
    there.says.gives_keys.store(true, SeqCst);
    let why = silent.read_sealed(&checked(), ask(named("parts"), 0)).await;
    assert!(why.unwrap_err().message().contains("no records"));
}

/// By its id too an object is read only while a name leads to it, and over gRPC as over the framed
/// binding.
#[tokio::test(flavor = "multi_thread")]
async fn what_was_replaced_is_not_there_and_grpc_asks_the_same() {
    let there = there(DedupPolicy::TenantIsolated);
    let old = upload(&there.gw, "n", &[noise(10)]).await;
    let new = upload(&there.gw, "n", &[noise(11)]).await;
    let why = refused(&there, &checked(), old).await;
    assert_eq!(why.code(), Code::NotFound);
    let count = || there.gw.bytes_read.load(SeqCst);
    let before = count();
    there.sealed(ask(by_id(new), 0)).await.unwrap();
    assert_eq!(count() - before, 11);
    let adapter = GrpcAdapter::new(Arc::new(there.server));
    let why = adapter.read_sealed(tonic::Request::new(ask(by_id(new), 0)));
    let why = why.await.unwrap_err();
    assert!(why.message().contains("certificate"), "{why}");
}

/// `I-Acc2`: who may not read the object hears what they hear of `GetObject`, and not whether the
/// bucket is open.
#[tokio::test(flavor = "multi_thread")]
async fn who_may_not_read_gets_no_key() {
    let there = there(DedupPolicy::TenantIsolated);
    let id = upload(&there.gw, "parts", &[noise(10)]).await;
    there
        .rights
        .set(Some((Vec::new(), kiseki_common::rights::Source::Stored)));
    for open in [true, false] {
        there.says.gives_keys.store(open, SeqCst);
        let why = refused(&there, &checked(), id).await;
        let asked = ask(by_id(id), 0);
        let get = np::GetObjectRequest {
            control: asked.control,
            namespace_id: asked.namespace_id,
            key: Some(np::get_object_request::Key::CompositionId(
                pb::CompositionId {
                    value: id.0.to_string(),
                },
            )),
            ..Default::default()
        };
        let as_get = there.server.get_object(&checked(), get).await.unwrap_err();
        assert_eq!(
            (why.code(), why.message()),
            (as_get.code(), as_get.message())
        );
        assert!(matches!(
            why.code(),
            Code::NotFound | Code::PermissionDenied
        ));
    }
}

/// B3: an answer that no message holds is not begun.
#[tokio::test(flavor = "multi_thread")]
async fn a_part_that_fits_into_no_answer_is_refused() {
    let there = there(DedupPolicy::TenantIsolated);
    let id = upload(&there.gw, "parts", &[noise((64 << 20) + 1), noise(5)]).await;
    for from in [0, (64 << 20) + 1] {
        let answer = there.sealed(ask(by_id(id), from));
        assert_eq!(answer.await.unwrap_err().code(), Code::OutOfRange);
    }
}

/// A client with a certificate of the cluster's CA, at a server that has a sealed link.
mod link {
    use super::*;
    use aws_lc_rs::signature::{EcdsaKeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
    use kiseki_gateway::native::san_interceptor::NullAuditSink;
    use kiseki_gateway::native::sealed_link::{limits::Limits, SealedLink};
    use kiseki_gateway::native::tcp_framed::principal::TcpFramedPrincipal;
    use kiseki_proto::attestation::CxiAttestationEnvelope;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    struct Linked {
        there: There,
        address: String,
        certificate: Vec<u8>,
        key: Vec<u8>,
    }

    fn san() -> String {
        format!("spiffe://kiseki/tenant/{}", TENANT.0)
    }

    async fn linked() -> Linked {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let mut ca = rcgen::CertificateParams::new(vec![]).unwrap();
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let pem = ca.clone().self_signed(&ca_key).unwrap().pem();
        let issuer = rcgen::Issuer::new(ca, ca_key);
        let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
        let uri = rcgen::SanType::URI(san().try_into().unwrap());
        params.subject_alt_names.push(uri);
        let key = rcgen::KeyPair::generate().unwrap();
        let certificate = params.signed_by(&key, &issuer).unwrap().der().to_vec();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let verifier =
            kiseki_transport::TlsConfig::client_cert_verifier(pem.as_bytes(), None).unwrap();
        let (audit, limits) = (Arc::new(NullAuditSink), Limits::default());
        let link = Arc::new(SealedLink::new(address.clone(), verifier, audit, limits, 0));
        tokio::spawn(Arc::clone(&link).run(listener));
        let mut there = there(DedupPolicy::TenantIsolated);
        there.server = there.server.with_sealed_link(Some(link));
        Linked {
            there,
            address,
            certificate,
            key: key.serialize_der(),
        }
    }

    impl Linked {
        fn by(&self) -> TcpFramedPrincipal {
            TcpFramedPrincipal::new(san(), ConnectionId(1)).showing(Shown::by(&self.certificate))
        }

        async fn keys(&self, key: Key, from: u64) -> Result<np::ReadSealedKeysResponse, Status> {
            let server = &self.there.server;
            server.read_sealed_keys(&self.by(), ask(key, from)).await
        }

        async fn fetch(&self, answer: &np::ReadSealedKeysResponse) -> np::ReadSealedResponse {
            let nonce = answer.ticket.as_slice().try_into().unwrap();
            let now = std::time::SystemTime::now();
            let now = now.duration_since(std::time::UNIX_EPOCH).unwrap();
            let now = u64::try_from(now.as_millis()).unwrap();
            let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &self.key);
            let signed = CxiAttestationEnvelope::signed(&san(), now, &nonce);
            let random = aws_lc_rs::rand::SystemRandom::new();
            let signature = key.unwrap().sign(&random, &signed).unwrap();
            let envelope = CxiAttestationEnvelope {
                cert_chain_der: vec![self.certificate.clone()],
                canonical_san: san(),
                issued_at_ms: now,
                nonce,
                signature: signature.as_ref().to_vec(),
            };
            assert_eq!(answer.address, self.address);
            let mut link = tokio::net::TcpStream::connect(&answer.address)
                .await
                .unwrap();
            link.write_all(&envelope.write()).await.unwrap();
            assert_eq!(link.read_u8().await.unwrap(), 0);
            let seal_key = answer.seal_key.as_slice().try_into().unwrap();
            let seal_key = zeroize::Zeroizing::new(seal_key);
            let mut pieces = Vec::new();
            for (place, said) in (0..).zip(&answer.pieces) {
                let mut piece = said.piece.clone().unwrap();
                assert_eq!(piece.ciphertext, [0; 0]);
                piece.ciphertext = vec![0; said.stored as usize];
                link.read_exact(&mut piece.ciphertext).await.unwrap();
                let seal = said.seal.as_slice().try_into().unwrap();
                let sent = &piece.ciphertext;
                assert!(kiseki_crypto::aead::is_vouched(
                    &seal_key, place, sent, seal
                ));
                pieces.push(piece);
            }
            np::ReadSealedResponse {
                etag: answer.etag.clone(),
                size: answer.size,
                pieces,
            }
        }
    }

    /// The keys are on record with what they open, as in an answer that has the content in it.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_content_comes_apart_from_its_keys() {
        let linked = linked().await;
        let parts = [vec![b'a'; 100_000], noise(70_000), vec![], noise(5)];
        let whole = parts.concat();
        let id = upload(&linked.there.gw, "parts", &parts).await;
        linked.there.records.take();
        for (key, from) in [(named("parts"), 0), (by_id(id), 100_000)] {
            let answer = linked.keys(key, from).await.unwrap();
            let printed = format!("{answer:?}");
            assert!(
                !printed.contains("key") && printed.len() < 1000,
                "{printed}"
            );
            let got = linked.fetch(&answer).await;
            let begins = usize::try_from(from).unwrap();
            assert_eq!(opened(&got), (from, whole[begins..].to_vec()));
            assert_eq!(got.size, whole.len() as u64);
            let [record] = &linked.there.records.take()[..] else {
                panic!("one record: of the keys")
            };
            let is = (record.operation, record.outcome, record.object);
            assert_eq!(is, (Operation::ReadSealed, Outcome::Done, Some(id)));
            assert_eq!(record.bytes, whole.len() as u64 - from);
        }
        // At the end there is nothing to fetch, and it takes no place.
        for _ in 0..3 {
            let answer = linked.keys(by_id(id), whole.len() as u64).await.unwrap();
            assert!(answer.pieces.is_empty() && answer.ticket.is_empty());
            assert_eq!(answer.seal_key, [0; 0]);
        }
    }

    /// Before anything is read. Each answer has a key and a ticket of its own. What has nothing to
    /// be fetched takes no room.
    #[tokio::test(flavor = "multi_thread")]
    async fn who_does_not_fetch_gets_no_more() {
        let linked = linked().await;
        let noise = noise(56 << 20);
        let id = upload(&linked.there.gw, "parts", &[noise]).await;
        let first = linked.keys(by_id(id), 0).await.unwrap();
        linked.there.records.take();
        let count = || linked.there.gw.bytes_read.load(SeqCst);
        let before = count();
        let why = linked.keys(by_id(id), 0).await.unwrap_err();
        assert_eq!(why.code(), Code::Unavailable, "{why}");
        assert_eq!(count(), before);
        assert_eq!(linked.there.records.take()[0].outcome, Outcome::Unavailable);
        // Another client of the tenant has a share of its own.
        let mut other = rcgen::CertificateParams::new(vec![]).unwrap();
        let uri = rcgen::SanType::URI(san().try_into().unwrap());
        other.subject_alt_names.push(uri);
        let key = rcgen::KeyPair::generate().unwrap();
        let other = other.self_signed(&key).unwrap();
        let other = TcpFramedPrincipal::new(san(), ConnectionId(2)).showing(Shown::by(other.der()));
        let got = linked
            .there
            .server
            .read_sealed_keys(&other, ask(by_id(id), 0));
        linked.fetch(&got.await.unwrap()).await;
        // As much as one may have, to less than the least that an answer counts.
        let rest = [super::noise((29 << 20) + 330_000)];
        let rest = upload(&linked.there.gw, "rest", &rest).await;
        let rest = linked.keys(by_id(rest), 0).await.unwrap();
        assert_ne!(rest.ticket, [0; 0]);
        let end = linked.keys(by_id(id), 56 << 20).await.unwrap();
        assert!(end.pieces.is_empty() && end.ticket.is_empty());
        linked.fetch(&first).await;
        let second = linked.keys(by_id(id), 0).await.unwrap();
        assert_ne!(first.seal_key, second.seal_key);
        assert_ne!(first.ticket, second.ticket);
    }

    /// What is stored compressed takes as much room as it has there.
    #[tokio::test(flavor = "multi_thread")]
    async fn room_is_for_what_is_kept() {
        let linked = linked().await;
        let long = [vec![b'a'; 56 << 20]];
        let id = upload(&linked.there.gw, "parts", &long).await;
        for _ in 0..8 {
            linked.keys(by_id(id), 0).await.unwrap();
        }
    }

    /// The same rules as for an answer that has the content in it.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_keys_where_they_are_not_given() {
        let linked = linked().await;
        let id = upload(&linked.there.gw, "parts", &[noise(1000)]).await;
        let there = &linked.there;
        there.records.take();
        let refused = |outcome| {
            let [record] = &there.records.take()[..] else {
                panic!("one record of each")
            };
            let is = (record.operation, record.outcome, record.namespace);
            assert_eq!(is, (Operation::ReadSealed, outcome, Some(NS)));
        };
        let asked = || ask(by_id(id), 0);
        let plain = TcpFramedPrincipal::new(san(), ConnectionId(1));
        let why = there.server.read_sealed_keys(&plain, asked()).await;
        assert!(why.unwrap_err().message().contains("certificate"));
        refused(Outcome::NotPermitted);
        there.says.gives_keys.store(false, SeqCst);
        let why = linked.keys(by_id(id), 0).await.unwrap_err();
        assert_eq!(why.message(), SERVER_ONLY);
        refused(Outcome::NotPermitted);
        there.says.gives_keys.store(true, SeqCst);

        // Over gRPC there is no such answer.
        let why = there.server.read_sealed_keys(&checked(), asked()).await;
        assert_eq!(why.unwrap_err().code(), Code::Unimplemented);
        refused(Outcome::Invalid);

        let without = super::there(DedupPolicy::TenantIsolated);
        let why = without.server.read_sealed_keys(&linked.by(), asked()).await;
        let why = why.unwrap_err();
        assert_eq!(why.code(), Code::FailedPrecondition);
        assert!(why.message().contains("no sealed link"), "{why}");
        assert_eq!(without.records.take()[0].namespace, Some(NS));
    }
}
