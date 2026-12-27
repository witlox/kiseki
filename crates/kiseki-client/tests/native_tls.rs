#![allow(clippy::unwrap_used, clippy::expect_used)]
//! I-Auth1: how a mount connects to a cluster that has TLS. The cluster's CA
//! signs the nodes' certificates and the tenants', so the client has to tell
//! them apart.

#[cfg(feature = "fuse")]
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use kiseki_client::native_remote::NativeRemoteGateway;
use kiseki_client::tls_files::TlsFiles;
use kiseki_client::token_file::TokenFile;
use kiseki_common::ids::OrgId;
use kiseki_gateway::native::san_interceptor::extract_canonical_tenant_san;
use kiseki_transport::config::TlsConfig;
use rcgen::{CertificateParams, Issuer, KeyPair, SanType};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const NODE: &str = "spiffe://cluster/fabric/node-1";
const ONE: &str = "spiffe://kiseki/tenant/00000000-0000-0000-0000-000000000001";
const TWO: &str = "spiffe://kiseki/tenant/00000000-0000-0000-0000-000000000002";

/// The tenant of a client's certificate, and the certificate.
type Client = (String, Vec<u8>);

struct Ca {
    dir: tempfile::TempDir,
    pem: String,
    issuer: Issuer<'static, KeyPair>,
}

impl Ca {
    fn new() -> Self {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = KeyPair::generate().unwrap();
        let pem = params.clone().self_signed(&key).unwrap().pem();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ca"), &pem).unwrap();
        let issuer = Issuer::new(params, key);
        Self { dir, pem, issuer }
    }

    fn sign(&self, san: &str, host: &str) -> (String, String) {
        self.sign_for(san, host, Duration::from_secs(3600))
    }

    fn sign_for(&self, san: &str, host: &str, life: Duration) -> (String, String) {
        let mut params = CertificateParams::new(vec![host.to_owned()]).unwrap();
        params
            .subject_alt_names
            .push(SanType::URI(san.try_into().unwrap()));
        params.not_after = (std::time::SystemTime::now() + life).into();
        let key = KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &self.issuer).unwrap();
        (cert.pem(), key.serialize_pem())
    }

    /// The client's files, with a new certificate of `san` in them.
    fn files(&self, san: &str) -> TlsFiles {
        self.files_for(san, Duration::from_secs(3600))
    }

    fn files_for(&self, san: &str, life: Duration) -> TlsFiles {
        let (cert, key) = self.sign_for(san, "client", life);
        let at = |name| Some(self.dir.path().join(name));
        std::fs::write(at("cert").unwrap(), cert).unwrap();
        std::fs::write(at("key").unwrap(), key).unwrap();
        TlsFiles::of(at("ca"), at("cert"), at("key"))
            .unwrap()
            .unwrap()
    }

    async fn server(&self, san: &str, host: &str) -> (String, mpsc::UnboundedReceiver<Client>) {
        self.server_of(&self.pem, san, host).await
    }

    /// A server with a certificate of `san` for `host`, for clients of `ca`.
    /// It says who connects, and hangs up on the first one.
    async fn server_of(
        &self,
        ca: &str,
        san: &str,
        host: &str,
    ) -> (String, mpsc::UnboundedReceiver<Client>) {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let (cert, key) = self.sign(san, host);
        let ca = ca.as_bytes();
        let config = TlsConfig::server_config(ca, cert.as_bytes(), key.as_bytes()).unwrap();
        let tls = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (said, tenants) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut open = Vec::new();
            let mut first = true;
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let Ok(conn) = tls.accept(tcp).await else {
                    continue;
                };
                let leaf = &conn.get_ref().1.peer_certificates().unwrap()[0];
                let san = extract_canonical_tenant_san(leaf).unwrap();
                let _ = said.send((san.as_str().to_owned(), leaf.to_vec()));
                if !std::mem::take(&mut first) {
                    open.push(conn);
                }
            }
        });
        (addr, tenants)
    }
}

async fn connect(addr: &str, files: TlsFiles) -> std::io::Result<NativeRemoteGateway> {
    let one = OrgId(uuid::Uuid::from_u128(1));
    let connecting = NativeRemoteGateway::connect_tls(addr.to_owned(), files, one, 1, None);
    tokio::time::timeout(Duration::from_secs(5), connecting)
        .await
        .expect("an answer")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_is_told_from_a_tenant_and_from_another_host() {
    let ca = Ca::new();
    let (node, mut tenants) = ca.server(NODE, "127.0.0.1").await;
    let _open = connect(&node, ca.files(ONE)).await.expect("a node");
    assert_eq!(tenants.recv().await.unwrap().0, ONE);

    let (tenant, _) = ca.server(TWO, "127.0.0.1").await;
    let why = connect(&tenant, ca.files(ONE)).await.err();
    assert!(why.is_some(), "a tenant posed as a node");

    let (other, _) = ca.server(NODE, "127.0.0.2").await;
    let why = connect(&other, ca.files(ONE)).await.err();
    assert!(why.is_some(), "a node posed as another");

    let (foreign, _) = Ca::new().server(NODE, "127.0.0.1").await;
    let why = connect(&foreign, ca.files(ONE)).await.err();
    assert!(why.is_some(), "a node of another cluster");
}

/// Never the same without TLS, whatever answers.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_without_tls_gets_nothing_but_a_handshake() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let ca = Ca::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut first = [0; 1];
        tcp.read_exact(&mut first).await.unwrap();
        tcp.write_all(&[0; 64]).await.unwrap();
        let again = tokio::time::timeout(Duration::from_millis(300), listener.accept()).await;
        (first[0], again.is_ok())
    });
    assert!(connect(&addr, ca.files(ONE)).await.is_err());
    let handshake = 22;
    assert_eq!(server.await.unwrap(), (handshake, false));
}

const SOON: Duration = Duration::from_secs(5);

/// Ask on `gw` until a client connects or the time is over.
async fn next(
    gw: &NativeRemoteGateway,
    clients: &mut mpsc::UnboundedReceiver<Client>,
    limit: Duration,
) -> Option<Client> {
    let asking = async {
        loop {
            let _ = gw.accepted(OrgId(uuid::Uuid::from_u128(1))).await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        client = clients.recv() => client,
        () = asking => None,
        () = tokio::time::sleep(limit) => None,
    }
}

/// Built with others the client finds two cryptographic libraries in it, and
/// rustls does not choose. No server here, which would have chosen for it.
#[tokio::test(flavor = "multi_thread")]
async fn the_client_needs_nobody_to_choose_its_cryptography() {
    let ca = Ca::new();
    let why = connect("127.0.0.1:1", ca.files(ONE)).await.err().unwrap();
    assert_eq!(why.kind(), std::io::ErrorKind::ConnectionRefused, "{why}");
}

/// A certificate is replaced before it expires. The mount goes on with the
/// new one without being started again, but not as another tenant.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_connection_takes_the_certificate_that_is_there_now() {
    let ca = Ca::new();
    let (node, mut clients) = ca.server(NODE, "127.0.0.1").await;
    let gw = connect(&node, ca.files(ONE)).await.unwrap();
    let first = clients.recv().await.unwrap();

    let _ = ca.files(TWO);
    let other = next(&gw, &mut clients, Duration::from_millis(300)).await;
    assert!(other.is_none(), "the mount turned into another tenant's");

    let _ = ca.files(ONE);
    let second = next(&gw, &mut clients, SOON).await.expect("a connection");
    assert_eq!(second.0, ONE);
    assert_ne!(second.1, first.1, "the old certificate");
}

/// I-Acc1: a server takes no request with a certificate that has expired, on an open
/// connection either. So a mount changes over to a new one before that.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_is_left_before_its_certificate_expires() {
    let ca = Ca::new();
    let (node, mut clients) = ca.server(NODE, "127.0.0.1").await;
    let short = ca.files_for(ONE, Duration::from_secs(34));
    let gw = connect(&node, short).await.unwrap();
    clients.recv().await.unwrap();
    // The server hung up on the first one. The second one stands.
    let second = next(&gw, &mut clients, SOON).await.expect("a connection");
    let _ = ca.files(ONE);
    let early = next(&gw, &mut clients, Duration::from_millis(300)).await;
    assert!(early.is_none(), "there was time");
    // This server answers nothing, so whoever asks before that waits on the second one.
    let waiting = gw.clone();
    let waiting =
        tokio::spawn(async move { waiting.accepted(OrgId(uuid::Uuid::from_u128(1))).await });
    tokio::time::sleep(Duration::from_secs(4)).await;
    let third = next(&gw, &mut clients, SOON).await.expect("a connection");
    assert_ne!(third.1, second.1, "the old certificate");
    // I-CC12: a wipe closes the one that was left, too, if somebody waits on it.
    assert!(!waiting.is_finished());
    kiseki_client::posix::PosixServer::let_go(&gw);
    let ended = tokio::time::timeout(Duration::from_secs(1), waiting).await;
    ended.expect("it ends").unwrap().unwrap_err();
}

/// A client is connected before the server has looked at its certificate.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_refuses_the_certificate_does_not_answer() {
    let (ca, other) = (Ca::new(), Ca::new());
    let (node, _) = ca.server_of(&other.pem, NODE, "127.0.0.1").await;
    let one = OrgId(uuid::Uuid::from_u128(1));
    if let Ok(gw) = connect(&node, ca.files(ONE)).await {
        let answer = tokio::time::timeout(SOON, gw.accepted(one)).await;
        assert!(answer.expect("at once").is_err());
    }
}

/// The server may be waiting for a key server that is down. The mount comes
/// up without content then, and shows it once the key is confirmed.
#[tokio::test]
async fn a_server_that_is_slow_to_answer_has_accepted() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let connecting = NativeRemoteGateway::connect_plaintext(addr, 1);
    let (gw, conn) = tokio::join!(connecting, listener.accept());
    let (gw, _open) = (gw.unwrap(), conn.unwrap());
    tokio::time::pause();
    let one = OrgId(uuid::Uuid::from_u128(1));
    gw.accepted(one).await.expect("silence is no refusal");
}

/// A server that writes down each request: its connection, its verb and, if it
/// shows one, its token. It takes the token "….good" only.
async fn listens(ca: &Ca) -> (String, mpsc::UnboundedReceiver<(usize, String, String)>) {
    use kiseki_proto::native_contract::wire_tcp_framed as wire;
    use kiseki_proto::v1::native::{GetTenantKeyStateResponse, TenantKeyState};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let (cert, key) = ca.sign(NODE, "127.0.0.1");
    let config =
        TlsConfig::server_config(ca.pem.as_bytes(), cert.as_bytes(), key.as_bytes()).unwrap();
    let tls = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (said, requests) = mpsc::unbounded_channel();
    let healthy = GetTenantKeyStateResponse {
        state: TenantKeyState::Healthy as i32,
        age_ms: 0,
    };
    let healthy = postcard::to_allocvec(&healthy).unwrap();
    tokio::spawn(async move {
        let mut nth = 0;
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            nth += 1;
            let mut conn = tls.accept(tcp).await.unwrap();
            let (said, healthy) = (said.clone(), healthy.clone());
            tokio::spawn(async move {
                let mut holds = true;
                while let Ok(length) = conn.read_u32().await {
                    let mut body = vec![0; length as usize];
                    conn.read_exact(&mut body).await.unwrap();
                    let asked = wire::decode_request_frame(&body).unwrap();
                    let shown = String::from_utf8(asked.bulk.to_vec()).unwrap();
                    let verb = asked.verb_tag.to_owned();
                    let (status, meta) = match verb.as_str() {
                        wire::VERB_SHOW_TOKEN => {
                            holds = shown.rsplit('.').next() == Some("good");
                            (wire::WireStatus::Ok, Vec::new())
                        }
                        _ if holds => (wire::WireStatus::Ok, healthy.clone()),
                        _ => (wire::WireStatus::Unauthenticated, b"expired".to_vec()),
                    };
                    let answer =
                        wire::encode_response_frame(status, asked.request_id, &meta, &[]).unwrap();
                    let _ = said.send((nth, verb, shown));
                    conn.write_all(&answer).await.unwrap();
                }
            });
        }
    });
    (addr, requests)
}

/// What Alice's provider signs, or does not.
fn token(signature: &str) -> String {
    use base64::prelude::{Engine as _, BASE64_URL_SAFE_NO_PAD};
    let says = BASE64_URL_SAFE_NO_PAD.encode(r#"{"iss":"https://idp.example","sub":"alice"}"#);
    format!("e30.{says}.{signature}")
}

/// I-Acc1: a request that went out before the server knows who sends it would
/// be judged as anyone's.
#[tokio::test(flavor = "multi_thread")]
async fn each_connection_shows_the_token_before_anything_else() {
    let ca = Ca::new();
    let (node, mut requests) = listens(&ca).await;
    let file = ca.dir.path().join("token");
    std::fs::write(&file, token("good")).unwrap();
    let tokens = TokenFile::open(file).await.unwrap();
    let one = OrgId(uuid::Uuid::from_u128(1));
    let gw = NativeRemoteGateway::connect_tls(node, ca.files(ONE), one, 2, Some(tokens));
    let gw = gw.await.unwrap();
    let mut said = Vec::new();
    for _ in 0..4 {
        gw.accepted(one).await.unwrap();
    }
    while let Ok(request) = requests.try_recv() {
        said.push(request);
    }
    for connection in 1..=2 {
        let of_it: Vec<_> = said.iter().filter(|(nth, ..)| *nth == connection).collect();
        let verbs: Vec<_> = of_it.iter().map(|(_, verb, _)| verb.as_str()).collect();
        let asks = "get_tenant_key_state";
        assert_eq!(verbs, ["show_token", asks, asks], "once is enough");
        assert_eq!(of_it[0].2, token("good"));
    }
    // A connection that is opened later knows no more than the first ones.
    kiseki_client::posix::PosixServer::let_go(&gw);
    gw.accepted(one).await.unwrap();
    assert_eq!(requests.recv().await.unwrap().1, "show_token");
}

/// Whoever is not believed gets no mount that then refuses everything.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_that_is_refused_is_said_at_the_start() {
    use kiseki_client::posix::{CallError, PosixServer as _};
    let ca = Ca::new();
    let (node, _requests) = listens(&ca).await;
    let file = ca.dir.path().join("token");
    std::fs::write(&file, token("bad")).unwrap();
    let tokens = TokenFile::open(file).await.unwrap();
    let one = OrgId(uuid::Uuid::from_u128(1));
    let gw = NativeRemoteGateway::connect_tls(node, ca.files(ONE), one, 1, Some(tokens));
    let gw = gw.await.unwrap();
    let why = gw.accepted(one).await.unwrap_err();
    assert_eq!(why.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(why.to_string().contains("expired"), "{why}");
    let why = gw.call("get_attr", Vec::new(), Vec::new()).await;
    assert_eq!(why, Err(CallError::NotBelieved));
}

/// I-CC12: after a wipe the buffers of the connections are gone as well.
#[tokio::test(flavor = "multi_thread")]
async fn a_wipe_closes_the_connections() {
    use kiseki_client::posix::PosixServer as _;
    let ca = Ca::new();
    let (node, mut clients) = ca.server(NODE, "127.0.0.1").await;
    let gw = connect(&node, ca.files(ONE)).await.unwrap();
    clients.recv().await.unwrap();
    // The server hangs up on the first connection only.
    next(&gw, &mut clients, SOON).await.expect("a second one");
    let idle = next(&gw, &mut clients, Duration::from_millis(100)).await;
    assert!(idle.is_none(), "a connection that works is kept");
    gw.let_go();
    next(&gw, &mut clients, SOON).await.expect("a third one");
}

/// I-CC12: a file system that does not answer holds up neither what else the
/// thread has to do, which can be a wipe, nor a caller with a time limit.
#[test]
fn a_file_that_cannot_be_read_blocks_no_thread() {
    let (done, waits) = std::sync::mpsc::channel();
    let ca = Ca::new();
    let key = ca.dir.path().join("key");
    std::thread::spawn(move || {
        let one_thread = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        one_thread.block_on(async {
            let (node, _clients) = ca.server(NODE, "127.0.0.1").await;
            let files = ca.files(ONE);
            std::fs::remove_file(ca.dir.path().join("key")).unwrap();
            let fifo = std::process::Command::new("mkfifo")
                .arg(ca.dir.path().join("key"))
                .status();
            assert!(fifo.unwrap().success());
            let limit = Duration::from_millis(100);
            let connecting = NativeRemoteGateway::connect_tls(
                node,
                files,
                OrgId(uuid::Uuid::from_u128(1)),
                1,
                None,
            );
            let ended = tokio::time::timeout(limit, connecting).await;
            done.send(ended.is_err()).unwrap();
        });
        one_thread.shutdown_background();
    });
    let timed_out = waits.recv_timeout(SOON);
    // Lets whoever waits for the file go.
    let _ = std::fs::OpenOptions::new().write(true).open(key);
    assert_eq!(timed_out, Ok(true), "the thread waits for the file");
}

/// A key whose line breaks got lost on the way, and one in the wrong place.
#[tokio::test(flavor = "multi_thread")]
async fn an_error_does_not_quote_the_key() {
    let ca = Ca::new();
    let files = ca.files(ONE);
    let at = |name| ca.dir.path().join(name);
    let key = std::fs::read_to_string(at("key")).unwrap();
    let secret = key.lines().nth(1).unwrap();
    let one_line = key.replace('\n', "\\n");
    std::fs::write(at("key"), &one_line).unwrap();
    let why = connect("127.0.0.1:1", files.clone()).await.err().unwrap();
    assert!(why.to_string().contains("key is not valid PEM"), "not said");
    assert!(
        !format!("{why} {why:?}").contains(secret),
        "the key is told"
    );

    std::fs::write(at("cert"), &one_line).unwrap();
    let why = files.tenant().unwrap_err();
    assert!(
        !format!("{why} {why:?}").contains(secret),
        "the key is told"
    );
}

#[test]
fn the_certificate_says_which_tenant_is_mounted() {
    let ca = Ca::new();
    assert_eq!(
        ca.files(TWO).tenant().unwrap(),
        OrgId(uuid::Uuid::from_u128(2))
    );
    assert!(ca.files(NODE).tenant().is_err(), "a node is no tenant");
    assert!(ca.files("spiffe://kiseki/tenant/acme").tenant().is_err());
}

/// What is written to the sandbox is lost, so nobody gets it unasked: not
/// for a host whose name starts like the address of the S3 listener either.
#[cfg(feature = "fuse")]
#[test]
fn a_server_that_is_away_is_not_replaced_by_the_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let mut mount = std::process::Command::new(env!("CARGO_BIN_EXE_kiseki-client"))
        .args(["mount", "--seeds", "http-node.invalid:1", "--mountpoint"])
        .arg(dir.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    let ended = loop {
        match mount.try_wait().unwrap() {
            None if start.elapsed() < Duration::from_secs(15) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            ended => break ended,
        }
    };
    if ended.is_none() {
        let _ = mount.kill();
        let _ = mount.wait();
        let _ = std::process::Command::new("fusermount3")
            .arg("-uz")
            .arg(dir.path())
            .status();
    }
    assert!(ended.is_some_and(|e| !e.success()), "{ended:?}");
}

/// What the program says that is to mount with `args`, how it ends, and whether it
/// has taken away what was mounted there.
#[cfg(feature = "fuse")]
fn mounts(ca: &Ca, args: &[&Path]) -> (String, Option<i32>, bool) {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = ca.dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let (tool, taken) = (bin.join("fusermount3"), bin.join("taken"));
    std::fs::write(&tool, "#!/bin/sh\n: > \"${0%/*}/taken\"\n").unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let there = ca.dir.path().join("there");
    std::fs::create_dir_all(&there).unwrap();
    let ended = std::process::Command::new(env!("CARGO_BIN_EXE_kiseki-client"))
        // Nobody listens there.
        .args([
            "mount",
            "--endpoint",
            "kiseki://127.0.0.1:1",
            "--mountpoint",
        ])
        .arg(&there)
        .args(args)
        .env_clear()
        .env("PATH", &bin)
        .output()
        .unwrap();
    let said = String::from_utf8(ended.stderr).unwrap();
    (said, ended.status.code(), taken.exists())
}

/// Whoever sees a token can use it, and a mount that is not what was asked for is
/// none. Whatever is wrong, a mount that works stays.
#[cfg(feature = "fuse")]
#[test]
fn a_mount_that_cannot_be_who_it_should_be_changes_nothing() {
    let ca = Ca::new();
    let _ = ca.files(ONE);
    let at = |name: &str| ca.dir.path().join(name);
    std::fs::write(at("token"), token("good")).unwrap();
    let (option, file, none) = (Path::new("--token-file"), at("token"), at("none"));
    let (said, code, taken) = mounts(&ca, &[option, &file]);
    assert!(said.contains("--token-file needs TLS"), "{said}");
    assert_eq!((code, taken), (Some(2), false));

    let [ca_file, cert, key] = ["ca", "cert", "key"].map(at);
    let [a, b, c] = ["--ca", "--cert", "--key"].map(Path::new);
    let tls = [a, &*ca_file, b, &*cert, c, &*key];
    let (said, code, taken) = mounts(&ca, &[&tls[..], &[option, &none]].concat());
    assert!(said.contains("--token-file"), "{said}");
    assert_eq!((code, taken), (Some(2), false));
    let (said, code, taken) = mounts(&ca, &[&tls[..], &[option, &file]].concat());
    assert!(said.contains("native connect failed"), "{said}");
    assert_eq!((code, taken), (Some(1), false));
}
