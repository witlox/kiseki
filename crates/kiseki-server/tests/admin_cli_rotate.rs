//! `kiseki-admin keys rotate` asks the keyservers in turn, but goes on to
//! the next only when nothing was attempted: otherwise one command could
//! rotate the system key twice.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use kiseki_keymanager::grpc::NOT_LEADER;
use kiseki_proto::v1 as pb;
use pb::key_manager_service_server::{KeyManagerService, KeyManagerServiceServer};
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, SanType};
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};
use tonic::{Request, Response, Status};

/// A keyserver that gives one answer to a rotation and keeps the reasons it
/// was given.
#[derive(Clone)]
struct Keyserver {
    answer: Result<u64, Status>,
    asked: Arc<Mutex<Vec<String>>>,
}

#[tonic::async_trait]
impl KeyManagerService for Keyserver {
    async fn fetch_master_key(
        &self,
        _: Request<pb::FetchMasterKeyRequest>,
    ) -> Result<Response<pb::FetchMasterKeyResponse>, Status> {
        Err(Status::unimplemented("not asked"))
    }
    async fn current_epoch(
        &self,
        _: Request<pb::CurrentEpochRequest>,
    ) -> Result<Response<pb::CurrentEpochResponse>, Status> {
        Err(Status::unimplemented("not asked"))
    }
    async fn health(
        &self,
        _: Request<pb::KeyManagerHealthRequest>,
    ) -> Result<Response<pb::KeyManagerHealthResponse>, Status> {
        Err(Status::unimplemented("not asked"))
    }
    async fn rotate_system_key(
        &self,
        request: Request<pb::RotateSystemKeyRequest>,
    ) -> Result<Response<pb::RotateSystemKeyResponse>, Status> {
        let reason = request.into_inner().triggered_by;
        self.asked.lock().expect("lock").push(reason);
        let value = self.answer.clone()?;
        Ok(Response::new(pb::RotateSystemKeyResponse {
            new_epoch: Some(pb::KeyEpoch { value }),
        }))
    }
}

struct Ca {
    pem: String,
    issuer: Issuer<'static, KeyPair>,
}

impl Ca {
    fn new() -> Self {
        let mut params = CertificateParams::new(Vec::<String>::new()).expect("params");
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.distinguished_name.push(DnType::CommonName, "ca");
        let key = KeyPair::generate().expect("key");
        let pem = params.self_signed(&key).expect("sign").pem();
        Self {
            pem,
            issuer: Issuer::new(params, key),
        }
    }

    /// A certificate naming `role` in the cluster, and its key.
    fn sign(&self, role: Option<&str>) -> (String, String) {
        let mut params = CertificateParams::new(vec!["localhost".to_owned()]).expect("params");
        params.subject_alt_names.extend(role.map(|role| {
            SanType::URI(
                format!("spiffe://cluster/{role}/x")
                    .try_into()
                    .expect("uri"),
            )
        }));
        let key = KeyPair::generate().expect("key");
        let cert = params.signed_by(&key, &self.issuer).expect("sign");
        (cert.pem(), key.serialize_pem())
    }
}

/// Run the command against one server per answer. Returns what it said and
/// the reasons that each server was given.
async fn rotate(role: &str, answers: Vec<Result<u64, Status>>) -> (Output, Vec<Vec<String>>) {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let ca = Ca::new();
    let mut addrs = Vec::new();
    let mut servers = Vec::new();
    for answer in answers {
        let (cert, key) = ca.sign(Some(role));
        let server = Keyserver {
            answer,
            asked: Arc::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a port");
        let port = listener.local_addr().expect("an address").port();
        addrs.push(format!("localhost:{port}"));
        servers.push(server.clone());
        let tls = ServerTlsConfig::new()
            .identity(Identity::from_pem(cert, key))
            .client_ca_root(Certificate::from_pem(&ca.pem));
        let router = Server::builder()
            .tls_config(tls)
            .expect("tls")
            .add_service(KeyManagerServiceServer::new(server))
            .serve_with_incoming(tonic::transport::server::TcpIncoming::from(listener));
        tokio::spawn(router);
    }
    let dir = tempfile::tempdir().expect("a directory");
    let file = |name: &str, text: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, text).expect("write");
        path
    };
    let (cert, key) = ca.sign(None);
    let files = [file("ca", &ca.pem), file("cert", &cert), file("key", &key)];
    let addrs = addrs.join(",");
    let said = tokio::task::spawn_blocking(move || run(&addrs, &files))
        .await
        .expect("run");
    let asked = |s: &Keyserver| s.asked.lock().expect("lock").clone();
    (said, servers.iter().map(asked).collect())
}

fn run(addrs: &str, [ca, cert, key]: &[impl AsRef<Path>; 3]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kiseki-admin"))
        .env_clear()
        .args(["--json", "keys", "rotate", "--reason", "because"])
        .args(["--keyserver", addrs])
        .arg("--ca")
        .arg(ca.as_ref())
        .arg("--cert")
        .arg(cert.as_ref())
        .arg("--key")
        .arg(key.as_ref())
        .output()
        .expect("run kiseki-admin")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_member_that_does_not_lead_is_passed_over() {
    let answers = vec![Err(Status::unavailable(NOT_LEADER)), Ok(4)];
    let (said, asked) = rotate("keyserver", answers).await;
    assert!(said.status.success(), "{said:?}");
    assert_eq!(
        String::from_utf8_lossy(&said.stdout).trim(),
        r#"{"epoch":4}"#
    );
    assert_eq!(asked, [["because"], ["because"]]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_leaves_the_outcome_open_ends_the_command() {
    let answers = vec![Err(Status::unavailable("key manager unavailable")), Ok(4)];
    let (said, asked) = rotate("keyserver", answers).await;
    assert!(!said.status.success(), "{said:?}");
    assert_eq!(asked, [vec!["because".to_owned()], vec![]]);
}

/// The admin's request goes to a keyserver only, not to whoever holds a
/// certificate of the cluster.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_without_the_keyserver_role_is_not_asked() {
    let (said, asked) = rotate("fabric", vec![Ok(4)]).await;
    assert!(!said.status.success(), "{said:?}");
    assert_eq!(asked, [Vec::<String>::new()]);
}

/// Without `--yes` and without the tenant id typed again, no keyserver is
/// asked: the address here answers nothing, so asking would be an error.
#[test]
fn a_shred_that_nobody_confirms_asks_no_keyserver() {
    for (typed, cancelled) in [("", true), ("t-2\n", true), ("t-1\n", false)] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_kiseki-admin"))
            .env_clear()
            .args(["keys", "shred", "t-1", "--keyserver", "127.0.0.1:1"])
            .args(["--ca", "none", "--cert", "none", "--key", "none"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run kiseki-admin");
        let mut stdin = child.stdin.take().expect("stdin");
        stdin.write_all(typed.as_bytes()).expect("type");
        drop(stdin);
        let said = child.wait_with_output().expect("wait");
        assert_eq!(said.status.success(), cancelled, "{typed:?}: {said:?}");
    }
}
