use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{EcdsaKeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
use rcgen::{CertificateParams, KeyPair, SanType};
use tokio::io::DuplexStream;

use super::tickets::Asker;
use super::*;

const MINE: OrgId = OrgId(uuid::Uuid::from_u128(7));
const OTHERS: OrgId = OrgId(uuid::Uuid::from_u128(8));

fn name(tenant: OrgId) -> String {
    format!("spiffe://kiseki/tenant/{}", tenant.0)
}

/// Who signs certificates.
struct Ca {
    pem: String,
    issuer: rcgen::Issuer<'static, KeyPair>,
}

/// A certificate, and its key.
#[derive(Clone)]
struct Client {
    certificate: Vec<u8>,
    key: Vec<u8>,
}

impl Ca {
    fn new() -> Self {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        let key = KeyPair::generate().unwrap();
        let pem = params.clone().self_signed(&key).unwrap().pem();
        let issuer = rcgen::Issuer::new(params, key);
        Self { pem, issuer }
    }

    fn sign(&self, params: &CertificateParams, key: &KeyPair) -> Client {
        let certificate = params.signed_by(key, &self.issuer).unwrap();
        Client {
            certificate: certificate.der().to_vec(),
            key: key.serialize_der(),
        }
    }

    fn client(&self, tenant: OrgId) -> Client {
        self.sign(&named(&[&name(tenant)]), &KeyPair::generate().unwrap())
    }

    fn revoked(&self, serial: &rcgen::SerialNumber) -> String {
        let list = rcgen::CertificateRevocationListParams {
            this_update: rcgen::date_time_ymd(2020, 1, 1),
            next_update: rcgen::date_time_ymd(4000, 1, 1),
            crl_number: rcgen::SerialNumber::from(1),
            issuing_distribution_point: None,
            revoked_certs: vec![rcgen::RevokedCertParams {
                serial_number: serial.clone(),
                revocation_time: rcgen::date_time_ymd(2020, 1, 1),
                reason_code: None,
                invalidity_date: None,
            }],
            key_identifier_method: rcgen::KeyIdMethod::Sha256,
        };
        list.signed_by(&self.issuer).unwrap().pem().unwrap()
    }
}

fn named(names: &[&str]) -> CertificateParams {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    for name in names {
        let uri = SanType::URI((*name).try_into().unwrap());
        params.subject_alt_names.push(uri);
    }
    params
}

impl Client {
    /// Its message, with a signature over what it says.
    fn says(&self, name: &str, issued_at_ms: u64, nonce: Ticket) -> CxiAttestationEnvelope {
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &self.key).unwrap();
        let signed = CxiAttestationEnvelope::signed(name, issued_at_ms, &nonce);
        let signature = key.sign(&SystemRandom::new(), &signed).unwrap();
        CxiAttestationEnvelope {
            cert_chain_der: vec![self.certificate.clone()],
            canonical_san: name.to_owned(),
            issued_at_ms,
            nonce,
            signature: signature.as_ref().to_vec(),
        }
    }
}

#[derive(Default)]
struct Heard(Mutex<Vec<String>>);

impl AuditSink for Heard {
    fn emit_security_failure(&self, _: &str, _: Option<&str>) {
        unreachable!("the address is known");
    }
    fn emit_security_failure_at(&self, reason: &str, listener: &str, peer: &str) {
        let what = format!("{reason} {listener} {peer}");
        self.0.lock().push(what);
    }
}

struct There {
    ca: Ca,
    link: Arc<SealedLink>,
    heard: Arc<Heard>,
}

fn peer() -> SocketAddr {
    ([10, 0, 0, 1], 999).into()
}

fn counters() -> Counters {
    let by = |name| {
        let opts = prometheus::Opts::new(name, "x");
        prometheus::IntCounterVec::new(opts, &["reason"]).unwrap()
    };
    Counters {
        throttled: by("t"),
        refused: by("r"),
        waiting: prometheus::IntGauge::new("w", "x").unwrap(),
        checked_in: prometheus::Histogram::with_opts(prometheus::HistogramOpts::new("c", "x"))
            .unwrap(),
    }
}

impl There {
    fn new() -> Self {
        Self::with(Limits::default())
    }

    fn with(limits: Limits) -> Self {
        Self::of(Ca::new(), None, limits)
    }

    fn of(ca: Ca, revoked: Option<&str>, limits: Limits) -> Self {
        let verifier = kiseki_transport::TlsConfig::client_cert_verifier(
            ca.pem.as_bytes(),
            revoked.map(str::as_bytes),
        );
        Self::judged_by(ca, verifier.unwrap(), limits)
    }

    fn judged_by(ca: Ca, verifier: Arc<dyn ClientCertVerifier>, limits: Limits) -> Self {
        let heard = Arc::new(Heard::default());
        let audit = Arc::clone(&heard) as _;
        let link = SealedLink::new("here:1".into(), verifier, audit, limits, 0);
        Self {
            ca,
            link: Arc::new(link.counting(counters())),
            heard,
        }
    }

    /// Something to fetch with the ticket `n`.
    fn keep(&self, n: u8, tenant: OrgId) -> Ticket {
        let asker = Asker::With([n; 32]);
        let room = self.link.tickets.room(tenant, asker, 4).unwrap();
        let pieces = vec![vec![n; 3], vec![], vec![n + 100]];
        self.link.tickets.keep([n; 32], pieces, room);
        [n; 32]
    }

    fn connect_from(&self, peer: SocketAddr, buffer: usize) -> DuplexStream {
        let (here, there) = tokio::io::duplex(buffer);
        let silent = self.link.is_silent(peer.ip());
        let link = Arc::clone(&self.link);
        tokio::spawn(async move { link.serve(there, peer, silent).await });
        here
    }

    fn connect(&self) -> DuplexStream {
        self.connect_from(peer(), 1 << 16)
    }

    /// What a new link answers to `bytes`, to its end.
    async fn answers(&self, bytes: &[u8]) -> Vec<u8> {
        let mut link = self.connect();
        link.write_all(bytes).await.unwrap();
        link.shutdown().await.unwrap();
        rest(&mut link).await
    }

    fn heard(&self) -> Vec<String> {
        std::mem::take(&mut self.heard.0.lock())
    }

    fn refused(&self, reason: &str) -> u64 {
        let counters = self.link.counters.as_ref().unwrap();
        counters.refused.with_label_values(&[reason]).get()
    }

    fn throttled(&self, reason: &str) -> u64 {
        let counters = self.link.counters.as_ref().unwrap();
        counters.throttled.with_label_values(&[reason]).get()
    }
}

async fn rest(link: &mut DuplexStream) -> Vec<u8> {
    let mut all = Vec::new();
    link.read_to_end(&mut all).await.unwrap();
    all
}

/// What is sent for the ticket `n`.
fn content(n: u8) -> [u8; 5] {
    [Answer::Taken as u8, n, n, n, n + 100]
}

async fn fetched(link: &mut DuplexStream) -> [u8; 5] {
    let mut got = [0; 5];
    link.read_exact(&mut got).await.unwrap();
    got
}

const REFUSED: [u8; 1] = [Answer::Refused as u8];
const NOT_NOW: [u8; 1] = [Answer::NotNow as u8];
const UNKNOWN: [u8; 1] = [Answer::Unknown as u8];

/// With a second ticket on the same link, which ends when it stays idle, or with a ticket that
/// was used.
#[tokio::test(start_paused = true)]
async fn a_client_fetches_what_its_tickets_stand_for() {
    let there = There::new();
    let me = there.ca.client(MINE);
    for (n, again) in [false, true].into_iter().enumerate() {
        let (first, second) = (there.keep(1, MINE), there.keep(2, MINE));
        let mut link = there.connect();
        let says = me.says(&name(MINE), now_ms(), first).write();
        link.write_all(&says).await.unwrap();
        assert_eq!(fetched(&mut link).await, content(1));
        link.write_all(&second).await.unwrap();
        assert_eq!(fetched(&mut link).await, content(2));
        if again {
            link.write_all(&first).await.unwrap();
            assert_eq!(rest(&mut link).await, UNKNOWN);
        } else {
            let began = tokio::time::Instant::now();
            assert_eq!(rest(&mut link).await, [0; 0]);
            assert_eq!(began.elapsed().as_secs(), GOOD_FOR.as_secs());
        }
        assert_eq!(there.refused("unknown_ticket"), n as u64);
    }
    assert_eq!(there.heard(), [""; 0]);
    let counters = there.link.counters.as_ref().unwrap();
    assert_eq!(counters.checked_in.get_sample_count(), 2);
    assert_eq!(counters.waiting.get(), 0);
}

/// Each is wrong in one thing. None gets the content, which stays there for who proves it is
/// theirs, and the audit log says why if the certificate was this cluster's.
#[tokio::test(start_paused = true)]
async fn who_does_not_prove_the_tenant_gets_nothing() {
    let there = There::with(Limits {
        failures: 1000,
        ..Limits::default()
    });
    let ticket = there.keep(1, MINE);
    let (ca, now) = (&there.ca, now_ms());
    let me = ca.client(MINE);
    let good = me.says(&name(MINE), now, ticket);
    let with = |client: &Client| client.says(&name(MINE), now, ticket);
    let of = |params: &CertificateParams| ca.sign(params, &KeyPair::generate().unwrap());
    let at = |issued| me.says(&name(MINE), issued, ticket);
    let but = |change: &dyn Fn(&mut CxiAttestationEnvelope)| {
        let mut changed = good.clone();
        change(&mut changed);
        changed
    };
    let p384 = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap();
    let p384 = ca.sign(&named(&[&name(MINE)]), &p384).certificate;
    let mut over = named(&[&name(MINE)]);
    over.not_after = rcgen::date_time_ymd(2020, 1, 1);
    let both = [&*name(MINE), &*name(OTHERS)];
    let other_key = ca.client(MINE).says(&name(MINE), now, ticket).signature;
    let chain = None;
    for (sent, label, on_record) in [
        (but(&|sent| sent.cert_chain_der.clear()), "chain", chain),
        (with(&Ca::new().client(MINE)), "chain", chain),
        (with(&of(&over)), "chain", chain),
        (
            with(&of(&named(&both))),
            "certificate",
            Some("MULTIPLE_TENANT_SANS"),
        ),
        (
            with(&of(&named(&["spiffe://cluster/fabric/1"]))),
            "certificate",
            Some("NOT_TENANT_ROLE"),
        ),
        (
            with(&ca.client(OTHERS)),
            "name",
            Some("ATTESTATION_SAN_MISMATCH"),
        ),
        (
            ca.client(OTHERS).says(&name(OTHERS), now, ticket),
            "others_ticket",
            Some("TICKET_OF_ANOTHER_TENANT"),
        ),
        (at(now - 31_000), "time", Some("ATTESTATION_TIME")),
        (at(now + 35_000), "time", Some("ATTESTATION_TIME")),
        (at(u64::MAX), "time", Some("ATTESTATION_TIME")),
        (
            but(&|sent| sent.cert_chain_der[0].clone_from(&p384)),
            "key",
            Some("ATTESTATION_KEY"),
        ),
        (
            but(&|sent| sent.signature.clone_from(&other_key)),
            "signature",
            Some("ATTESTATION_SIGNATURE"),
        ),
        (
            but(&|sent| sent.issued_at_ms += 1),
            "signature",
            Some("ATTESTATION_SIGNATURE"),
        ),
        (
            but(&|sent| sent.signature.clear()),
            "signature",
            Some("ATTESTATION_SIGNATURE"),
        ),
    ] {
        let before = there.refused(label);
        assert_eq!(there.answers(&sent.write()).await, REFUSED, "{label}");
        assert_eq!(there.refused(label), before + 1, "{label}");
        let on_record = on_record.map(|why| format!("{why} sealed-link 10.0.0.1"));
        assert_eq!(there.heard(), Vec::from_iter(on_record), "{label}");
    }
    // Made for another ticket.
    let other = there.keep(2, MINE);
    let moved = but(&|sent| sent.nonce = other);
    assert_eq!(there.answers(&moved.write()).await, REFUSED);
    assert_eq!(there.heard().len(), 1);
    for (ticket, n) in [(ticket, 1), (other, 2)] {
        let says = me.says(&name(MINE), now_ms() + 25_000, ticket);
        assert_eq!(there.answers(&says.write()).await, content(n));
    }
}

#[tokio::test(start_paused = true)]
async fn a_revoked_certificate_is_none() {
    let ca = Ca::new();
    let mut params = named(&[&name(MINE)]);
    let serial = rcgen::SerialNumber::from(77);
    params.serial_number = Some(serial.clone());
    let revoked = ca.sign(&params, &KeyPair::generate().unwrap());
    let list = ca.revoked(&serial);
    let there = There::of(ca, Some(&list), Limits::default());
    let ticket = there.keep(1, MINE);
    let says = |client: &Client| client.says(&name(MINE), now_ms(), ticket).write();
    assert_eq!(there.answers(&says(&revoked)).await, REFUSED);
    assert_eq!(there.refused("chain"), 1);
    let me = there.ca.client(MINE);
    assert_eq!(there.answers(&says(&me)).await, content(1));
}

/// Nothing is read from who has no good ticket, and they are no attempt of anybody.
#[tokio::test(start_paused = true)]
async fn a_ticket_that_is_none_ends_it_at_once() {
    let there = There::with(Limits {
        rate: 1,
        failures: 1,
        ..Limits::default()
    });
    let me = there.ca.client(MINE);
    let ticket = there.keep(1, MINE);
    for _ in 0..5 {
        let says = me.says(&name(MINE), now_ms(), [9; 32]).write();
        assert_eq!(there.answers(&says[..Head::LEN]).await, UNKNOWN);
    }
    let mut other = me.says(&name(MINE), now_ms(), ticket).write();
    other[0] = 2;
    assert_eq!(there.answers(&other).await, REFUSED);
    other[0] = 1;
    assert_eq!(there.answers(&other).await, content(1));
    let counts = ["unknown_ticket", "version"].map(|why| there.refused(why));
    assert_eq!(counts, [5, 1]);
}

/// The ticket stays good for when there is a place again.
#[tokio::test(start_paused = true)]
async fn who_comes_too_often_is_told_to_come_again() {
    let there = There::with(Limits {
        rate: 1,
        ..Limits::default()
    });
    let me = there.ca.client(MINE);
    let says = |n| me.says(&name(MINE), now_ms(), [n; 32]).write();
    there.keep(1, MINE);
    assert_eq!(there.answers(&says(1)).await, content(1));
    let second = there.keep(2, MINE);
    assert_eq!(there.answers(&says(2)).await, NOT_NOW);
    assert_eq!(there.throttled("rate_limit"), 1);
    assert_eq!(there.link.tickets.whose(&second), Some(MINE));
    // From another host.
    let mut link = there.connect_from(([10, 0, 0, 2], 1).into(), 1 << 16);
    link.write_all(&says(2)).await.unwrap();
    assert_eq!(fetched(&mut link).await, content(2));
}

#[tokio::test(start_paused = true)]
async fn what_does_not_come_whole_is_a_failure_and_what_is_too_long_is_not_read() {
    let there = There::with(Limits {
        failures: 2,
        ..Limits::default()
    });
    let me = there.ca.client(MINE);
    let ticket = there.keep(1, MINE);
    let says = me.says(&name(MINE), now_ms(), ticket);
    let mut long = says.clone();
    long.cert_chain_der.push(vec![0; 8192]);
    assert_eq!(there.answers(&long.write()).await, REFUSED);
    assert_eq!(there.throttled("oversize"), 1);
    let says = says.write();
    // One that ends, and one that stays.
    assert_eq!(there.answers(&says[..says.len() - 1]).await, REFUSED);
    let mut link = there.connect();
    link.write_all(&says[..says.len() - 1]).await.unwrap();
    let began = tokio::time::Instant::now();
    assert_eq!(rest(&mut link).await, REFUSED);
    let took = began.elapsed();
    assert!(took >= REST_WITHIN && took < REST_WITHIN + Duration::from_secs(1));
    assert_eq!(there.refused("incomplete"), 2);
    assert_eq!(there.answers(&says).await, NOT_NOW);
    assert_eq!(there.throttled("source_cooldown"), 1);
}

/// A link is the tenant's that proved it is theirs.
#[tokio::test(start_paused = true)]
async fn another_tenants_ticket_ends_the_link_and_stays() {
    let there = There::new();
    let (first, others) = (there.keep(1, MINE), there.keep(2, OTHERS));
    let me = there.ca.client(MINE);
    let mut link = there.connect();
    let says = me.says(&name(MINE), now_ms(), first).write();
    link.write_all(&says).await.unwrap();
    assert_eq!(fetched(&mut link).await, content(1));
    link.write_all(&others).await.unwrap();
    assert_eq!(rest(&mut link).await, REFUSED);
    let heard = ["TICKET_OF_ANOTHER_TENANT sealed-link 10.0.0.1"];
    assert_eq!(there.heard(), heard);
    assert_eq!(there.link.tickets.whose(&others), Some(OTHERS));
}

/// As long as the certificate, and no longer.
#[tokio::test]
async fn a_link_ends_with_the_certificate() {
    let there = There::new();
    let mut params = named(&[&name(MINE)]);
    let until = now_ms() / 1000 + 2;
    params.not_after = rcgen::date_time_ymd(1970, 1, 1) + Duration::from_secs(until);
    let me = there.ca.sign(&params, &KeyPair::generate().unwrap());
    let (first, second) = (there.keep(1, MINE), there.keep(2, MINE));
    let mut link = there.connect();
    let says = me.says(&name(MINE), now_ms(), first).write();
    link.write_all(&says).await.unwrap();
    assert_eq!(fetched(&mut link).await, content(1));
    tokio::time::sleep(Duration::from_millis(until * 1000 + 1000 - now_ms())).await;
    link.write_all(&second).await.unwrap();
    assert_eq!(rest(&mut link).await, REFUSED);
    assert_eq!(there.refused("expired"), 1);
    assert_eq!(there.link.tickets.whose(&second), Some(MINE));
}

/// Who says nothing goes after a second, or when others come, and shuts nobody out.
#[tokio::test(start_paused = true)]
async fn who_says_nothing_shuts_nobody_out() {
    let there = There::new();
    let me = there.ca.client(MINE);
    let ticket = there.keep(1, MINE);
    let from = |n: u16| -> SocketAddr {
        let [high, low] = n.to_be_bytes();
        ([10, 1, high, low], 1).into()
    };
    let mut mine: Vec<_> = (0..=SILENT_OF_A_HOST).map(|_| there.connect()).collect();
    let mut others: Vec<_> = (0..u16::try_from(SILENT).unwrap() - 32)
        .map(|n| there.connect_from(from(n), 1 << 16))
        .collect();
    let silent = || there.link.silent.lock().connected.len();
    assert_eq!(silent(), SILENT);
    // The oldest of this host is gone, and no other.
    assert_eq!(rest(&mut mine[0]).await, [0; 0]);
    let is_open = |link: &mut DuplexStream| {
        let mut byte = [0];
        let mut read = Box::pin(link.read(&mut byte));
        futures::FutureExt::now_or_never(&mut read).is_none()
    };
    assert!(mine[1..].iter_mut().chain(&mut others).all(is_open));
    assert_eq!(there.refused("pushed_out"), 1);
    // One more of another host: now the oldest of all.
    let mut last = there.connect_from(from(999), 1 << 16);
    assert_eq!(rest(&mut mine[1]).await, [0; 0]);
    assert!(is_open(&mut mine[2]) && is_open(&mut last));
    let says = me.says(&name(MINE), now_ms(), ticket).write();
    last.write_all(&says).await.unwrap();
    assert_eq!(fetched(&mut last).await, content(1));
    assert_eq!(silent(), SILENT - 1);
    tokio::time::sleep(HEAD_WITHIN + Duration::from_millis(10)).await;
    assert_eq!(rest(&mut mine[2]).await, [0; 0]);
    assert_eq!(silent(), 0);
    assert_eq!(there.refused("silent"), SILENT as u64 - 1);
}

/// Who was turned away and stays connected is one of them, for as long as they are.
#[tokio::test(start_paused = true)]
async fn who_was_turned_away_counts_until_they_are_gone() {
    let there = There::new();
    let me = there.ca.client(MINE);
    let says = me.says(&name(MINE), now_ms(), [9; 32]).write();
    let mut links = Vec::new();
    for _ in 0..=SILENT_OF_A_HOST {
        let mut link = there.connect();
        link.write_all(&says[..Head::LEN]).await.unwrap();
        let mut said = [0];
        link.read_exact(&mut said).await.unwrap();
        assert_eq!(said, UNKNOWN);
        links.push(link);
    }
    let silent = || there.link.silent.lock().connected.len();
    assert_eq!(silent(), SILENT_OF_A_HOST);
    // Each under one reason.
    assert_eq!(there.refused("unknown_ticket"), SILENT_OF_A_HOST as u64 + 1);
    assert_eq!(there.refused("pushed_out"), 0);
    tokio::time::sleep(DRAIN_FOR + Duration::from_millis(10)).await;
    assert_eq!(silent(), 0);
}

/// Both showed it while it was good, and one of them was faster.
#[tokio::test(start_paused = true)]
async fn of_two_links_with_one_ticket_one_gets_it() {
    let there = There::new();
    let me = there.ca.client(MINE);
    let says = me.says(&name(MINE), now_ms(), there.keep(1, MINE)).write();
    let mut links = [there.connect(), there.connect()];
    for link in &mut links {
        link.write_all(&says).await.unwrap();
        link.shutdown().await.unwrap();
    }
    let mut got = [rest(&mut links[0]).await, rest(&mut links[1]).await];
    got.sort();
    assert_eq!(got, [content(1).to_vec(), UNKNOWN.to_vec()]);
    // So both were checked.
    let checked = &there.link.counters.as_ref().unwrap().checked_in;
    assert_eq!(checked.get_sample_count(), 2);
    assert_eq!(there.refused("unknown_ticket"), 1);
}

/// More at the same moment than are kept silent.
#[tokio::test(start_paused = true)]
async fn what_has_come_is_answered_also_if_others_came_since() {
    let there = There::new();
    let me = there.ca.client(MINE);
    let ticket = there.keep(1, MINE);
    let (mut here, far) = tokio::io::duplex(1 << 16);
    let says = me.says(&name(MINE), now_ms(), ticket).write();
    here.write_all(&says).await.unwrap();
    let silent = there.link.is_silent(peer().ip());
    let _others: Vec<_> = (0..SILENT_OF_A_HOST).map(|_| there.connect()).collect();
    there.link.serve(far, peer(), silent).await;
    assert_eq!(rest(&mut here).await, content(1));
}

/// As one that does not hold.
#[derive(Debug)]
struct Panics(Arc<dyn ClientCertVerifier>);

impl ClientCertVerifier for Panics {
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        self.0.root_hint_subjects()
    }
    fn verify_client_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::server::danger::ClientCertVerified, rustls::Error> {
        panic!("a fault in the library")
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

#[tokio::test(start_paused = true)]
async fn a_check_that_panics_is_a_failure_and_gives_its_place_back() {
    let limits = Limits {
        failures: 3,
        workers: 1,
        ..Limits::default()
    };
    let there = There::new();
    let verifier = Arc::new(Panics(Arc::clone(&there.link.verifier)));
    let there = There::judged_by(there.ca, verifier, limits);
    let me = there.ca.client(MINE);
    let ticket = there.keep(1, MINE);
    let says = me.says(&name(MINE), now_ms(), ticket).write();
    for _ in 0..3 {
        assert_eq!(there.answers(&says).await, REFUSED);
    }
    assert_eq!(there.refused("chain"), 3);
    assert_eq!(there.answers(&says).await, NOT_NOW);
}

/// The certificate between it and the CA's comes along.
#[tokio::test(start_paused = true)]
async fn a_certificate_may_be_signed_by_one_between() {
    let there = There::new();
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
    let key = KeyPair::generate().unwrap();
    let between = there.ca.sign(&params, &key).certificate;
    let issuer = rcgen::Issuer::new(params, key);
    let own = KeyPair::generate().unwrap();
    let certificate = named(&[&name(MINE)]).signed_by(&own, &issuer).unwrap();
    let me = Client {
        certificate: certificate.der().to_vec(),
        key: own.serialize_der(),
    };
    let ticket = there.keep(1, MINE);
    let mut says = me.says(&name(MINE), now_ms(), ticket);
    assert_eq!(there.answers(&says.write()).await, REFUSED);
    says.cert_chain_der.push(between);
    assert_eq!(there.answers(&says.write()).await, content(1));
}

/// Its room is free again then.
#[tokio::test(start_paused = true)]
async fn who_does_not_read_is_cut_off() {
    let there = There::new();
    let me = there.ca.client(MINE);
    let asker = Asker::With([1; 32]);
    let bytes = 8 << 20;
    let room = there.link.tickets.room(MINE, asker, bytes).unwrap();
    let piece = vec![0; usize::try_from(bytes).unwrap()];
    there.link.tickets.keep([1; 32], vec![piece], room);
    let mut link = there.connect_from(peer(), 4096);
    let says = me.says(&name(MINE), now_ms(), [1; 32]).write();
    link.write_all(&says).await.unwrap();
    let used = || there.link.tickets.used();
    tokio::time::sleep(Duration::from_secs(13)).await;
    assert_eq!(used(), bytes);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(used(), 0);
    let got = rest(&mut link).await;
    assert!(got.len() < 10_000, "{}", got.len());
}

/// The accept loop, over TCP.
#[tokio::test]
async fn it_is_served_over_tcp() {
    let there = There::new();
    let me = there.ca.client(MINE);
    let ticket = there.keep(1, MINE);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(Arc::clone(&there.link).run(listener));
    let _silent = tokio::net::TcpStream::connect(address).await.unwrap();
    let mut link = tokio::net::TcpStream::connect(address).await.unwrap();
    let says = me.says(&name(MINE), now_ms(), ticket).write();
    link.write_all(&says).await.unwrap();
    let mut got = [0; 5];
    link.read_exact(&mut got).await.unwrap();
    assert_eq!(got, content(1));
    // What follows a refusal does not take the answer with it.
    let mut link = tokio::net::TcpStream::connect(address).await.unwrap();
    let sent = [&says[..], &[0; 10_000]].concat();
    link.write_all(&sent).await.unwrap();
    let mut all = Vec::new();
    link.read_to_end(&mut all).await.unwrap();
    assert_eq!(all, UNKNOWN);
}
