//! ADR-059 D3 over NFS: the client's tool makes a certificate from a token, and a client that
//! shows it is whom the token names.

use std::net::SocketAddr;
use std::path::Path;

use kiseki_client::remote_nfs::v4::Nfs4Client;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;

use super::kerberos::{message, send, Login};
use super::*;
use crate::steps::client_mount::OWNER;
use crate::steps::s3_keys::S3Keys;

/// Whoever may add makes a file there, which is then theirs alone.
pub(super) const MAY_ADD: &str = "allow every pass,list,add this,directories\n";

#[given("a 3-node mTLS kiseki cluster of its own")]
async fn given_own_cluster(w: &mut KisekiWorld) {
    let cluster = crate::steps::cluster_harness::ClusterHarness::start_mtls(3).await;
    let cluster = Arc::new(tokio::sync::Mutex::new(cluster.expect("a cluster")));
    w.cluster.cluster_guard = Some(cluster.lock_owned().await);
}

#[when("the identity provider of the tenant that NFS serves vouches for people who may add files")]
async fn when_people_of_nfs(w: &mut KisekiWorld) {
    w.s3_keys = S3Keys::about(&OWNER.to_string(), "default");
    let signer = Signer::new();
    enter_provider(w, &signer);
    set_rights(w, MAY_ADD);
    w.people.provider = Some(signer);
}

/// The tool makes a certificate for whom `token` names, in a new directory.
pub(super) async fn certificate_from(
    w: &KisekiWorld,
    token: &str,
) -> Result<tempfile::TempDir, String> {
    let token = rights_file(token);
    let (_dir, [ca, cert, key]) = certificate(w, OWNER);
    let out = tempfile::tempdir().expect("a directory");
    let client = crate::steps::multi_node_admin::find_kiseki_client().expect("kiseki-client");
    let port = cluster(w).node(3).ports.native_tcp;
    let mut command = std::process::Command::new(client);
    command
        .args(["nfs-certificate", "--ca", &ca, "--cert", &cert])
        .args(["--key", &key, "--token-file"])
        .arg(token.path())
        .args(["--endpoint", &format!("kiseki://127.0.0.1:{port}"), "--out"])
        .arg(out.path());
    let done = on_mount(move || command.output()).await.expect("it runs");
    if done.status.success() {
        return Ok(out);
    }
    Err(String::from_utf8_lossy(&done.stderr).into_owned())
}

/// A port of this machine behind which `port` is reached over TLS, with that certificate.
/// Each call goes with the ticket of `login`, if there is one. The port is there until the
/// scenario's runtime ends.
async fn over_tls(w: &KisekiWorld, port: u16, dir: &Path, login: Option<&Login>) -> SocketAddr {
    let (cert, key) = (dir.join("nfs.crt"), dir.join("nfs.key"));
    let login = login.cloned();
    let mut roots = rustls::RootCertStore::empty();
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let ca = CertificateDer::from_pem_file(certs.ca_path()).expect("the CA");
    roots.add(ca).expect("a root");
    let cert = CertificateDer::from_pem_file(&cert).expect("a certificate");
    let key = PrivateKeyDer::from_pem_file(&key).expect("a key");
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_root_certificates(roots)
        .with_client_auth_cert(vec![cert], key)
        .expect("a client's certificate");
    let tls = TlsConnector::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bound");
    let address = listener.local_addr().expect("an address");
    tokio::spawn(async move {
        while let Ok((mut near, _)) = listener.accept().await {
            let (tls, login) = (tls.clone(), login.clone());
            tokio::spawn(async move {
                let far = TcpStream::connect(("127.0.0.1", port)).await?;
                let name = ServerName::try_from("localhost").expect("a name");
                let mut far = tls.connect(name, far).await?;
                let Some(login) = login else {
                    return tokio::io::copy_bidirectional(&mut near, &mut far)
                        .await
                        .map(drop);
                };
                let mut context = login.context(port).await?;
                loop {
                    let call = message(&mut near).await?;
                    send(&mut far, &context.wrapped(&call)).await?;
                    let answer = message(&mut far).await?;
                    send(&mut near, &context.plain(&answer)).await?;
                }
            });
        }
    });
    address
}

/// What NFSv4 at `node` says to somebody with the certificate in `dir`, and a ticket.
pub(super) struct Asks<'a> {
    w: &'a KisekiWorld,
    dir: &'a Path,
    login: Option<&'a Login>,
}

impl<'a> Asks<'a> {
    pub(super) fn of(w: &'a KisekiWorld, dir: &'a Path) -> Self {
        let login = None;
        Self { w, dir, login }
    }

    pub(super) fn with(w: &'a KisekiWorld, dir: &'a Path, login: &'a Login) -> Self {
        let login = Some(login);
        Self { w, dir, login }
    }

    async fn at<T: Send + 'static>(
        &self,
        node: u64,
        ask: impl AsyncFnOnce(Nfs4Client) -> Result<T, kiseki_gateway::error::GatewayError>
            + Send
            + 'static,
    ) -> Result<T, String> {
        let port = cluster(self.w).node(node).ports.nfs_tcp;
        let address = over_tls(self.w, port, self.dir, self.login).await;
        let runtime = tokio::runtime::Handle::current();
        // The client waits for the answer on its thread.
        let told = on_mount(move || runtime.block_on(ask(Nfs4Client::v41(address)))).await;
        told.map_err(|e| e.to_string())
    }

    pub(super) async fn reads(&self, node: u64, name: &'static str) -> Result<String, String> {
        let got = self.at(node, async move |nfs| nfs.read_by_name(name, 64).await);
        got.await
            .map(|got| String::from_utf8_lossy(&got).into_owned())
    }

    pub(super) async fn writes(&self, node: u64, name: &'static str) -> Result<(), String> {
        let content = [(0, name.as_bytes().to_vec())];
        let write = async move |nfs: Nfs4Client| nfs.write_named_at_offsets(name, &content).await;
        self.at(node, write).await.map(drop)
    }
}

/// `NFS4ERR_ACCESS`: they may know that it is there, and no more.
pub(super) fn refused<T>(told: &Result<T, String>) -> bool {
    told.as_ref().is_err_and(|why| why.ends_with(" failed: 13"))
}

#[then(
    "within 60 seconds Alice and Bob each make a file over NFS, with a certificate from a token"
)]
async fn then_two_files_over_nfs(w: &mut KisekiWorld) {
    let until = Instant::now() + COUNTS;
    let mut dirs = Vec::new();
    for (who, node) in HERS_AND_HIS {
        let token = w.people.provider.as_ref().expect("a provider").token(who);
        let dir = loop {
            match certificate_from(w, &token).await {
                Ok(dir) => break dir,
                Err(why) => assert!(Instant::now() < until, "{who}: {why}"),
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        };
        let asks = Asks::of(w, dir.path());
        while let Err(why) = asks.writes(node, who).await {
            assert!(Instant::now() < until, "{who}: {why}");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        dirs.push(dir);
    }
    w.people.nfs = dirs;
}

#[then("each reads their own over NFS at every node, and is refused the other's")]
async fn then_each_their_own(w: &mut KisekiWorld) {
    let [hers, his] = &w.people.nfs[..] else {
        panic!("two certificates")
    };
    for node in NODES {
        for (dir, own, other) in [(hers, "alice", "bob"), (his, "bob", "alice")] {
            let asks = Asks::of(w, dir.path());
            let got = asks.reads(node, own).await;
            assert_eq!(got.as_deref(), Ok(own), "I-Acc1: node {node}");
            let got = asks.reads(node, other).await;
            assert!(
                refused(&got),
                "I-Acc2: node {node}: {own} reads {other}: {got:?}"
            );
        }
    }
}

/// The certificate of a machine of that tenant, which says nothing of who uses it.
pub(super) fn machine(w: &KisekiWorld) -> tempfile::TempDir {
    let (_dir, [_, cert, key]) = certificate(w, OWNER);
    let dir = tempfile::tempdir().expect("a directory");
    for (from, to) in [(cert, "nfs.crt"), (key, "nfs.key")] {
        std::fs::copy(from, dir.path().join(to)).expect("copied");
    }
    dir
}

#[then("a machine of that tenant that shows no identity reads and makes nothing there")]
async fn then_nobody_gets_nothing(w: &mut KisekiWorld) {
    let dir = machine(w);
    let asks = Asks::of(w, dir.path());
    for node in NODES {
        let read = asks.reads(node, "alice").await;
        assert!(refused(&read), "I-Acc2: node {node}: {read:?}");
        let made = asks.writes(node, "nobodys").await;
        assert!(refused(&made), "I-Acc3: node {node}: {made:?}");
    }
}

/// Whether a server of NFS on `port` answers a NULL to whoever has the certificate in `dir`,
/// and the ticket of `login`.
pub(super) async fn answers(w: &KisekiWorld, port: u16, dir: &Path, login: Option<&Login>) -> bool {
    let address = over_tls(w, port, dir, login).await;
    let mut stream = TcpStream::connect(address).await.expect("connected");
    // The xid, CALL, RPC 2, NFS, version 4, NULL, and no credentials.
    let call = [0x8000_0028_u32, 7, 0, 2, 100_003, 4, 0, 0, 0, 0, 0];
    let call: Vec<u8> = call.iter().flat_map(|word| word.to_be_bytes()).collect();
    stream.write_all(&call).await.expect("sent");
    let answer = tokio::time::timeout(Duration::from_secs(20), stream.read_u32()).await;
    answer.expect("an answer or an end").is_ok()
}

#[then("every node's data server takes her certificate too")]
async fn then_data_servers(w: &mut KisekiWorld) {
    for node in NODES {
        let port = cluster(w).node(node).ports.ds_tcp;
        let dir = w.people.nfs[0].path();
        assert!(answers(w, port, dir, None).await, "I-PN7: node {node}");
    }
}

#[then("within 60 seconds no NFS server takes her certificate, and all take one from a new token")]
async fn then_the_old_one_is_over(w: &mut KisekiWorld) {
    // What was issued up to 5 s after the end is ended with it.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let until = Instant::now() + COUNTS;
    let token = w
        .people
        .provider
        .as_ref()
        .expect("a provider")
        .token("alice");
    let new = certificate_from(w, &token)
        .await
        .expect("a new certificate");
    for node in NODES {
        let ports = &cluster(w).node(node).ports;
        for port in [ports.nfs_tcp, ports.ds_tcp] {
            while answers(w, port, w.people.nfs[0].path(), None).await {
                assert!(Instant::now() < until, "I-Acc9: node {node} at {port}");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            assert!(
                answers(w, port, new.path(), None).await,
                "node {node} at {port}"
            );
        }
        let asks = Asks::of(w, new.path());
        assert_eq!(asks.reads(node, "alice").await.as_deref(), Ok("alice"));
    }
}
