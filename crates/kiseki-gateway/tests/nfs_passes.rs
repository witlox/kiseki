//! ADR-059 D3: over NFS a client is whom the pass in its certificate names. It is asked at each
//! call, and a connection whose certificate is over ends in order.
#![cfg(feature = "native")]
#![allow(clippy::unwrap_used)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/lists.rs"]
mod lists;
#[path = "common/tls.rs"]
mod tls_client;

use kiseki_common::ids::{CompositionId, OrgId};
use kiseki_common::rights::{Entry, Requester, Right, Rights};
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs_ops::NfsContext;
use kiseki_gateway::nfs_pass::{GivenPass, NfsTls, NoPass, NoPasses, Passes};
use kiseki_gateway::nfs_server::serve_nfs_listener;
use kiseki_gateway::nfs_xdr::{XdrReader, XdrWriter};
use kiseki_gateway::ops::GatewayOps as _;
use kiseki_gateway::pnfs::{PnfsFhMacKey, PnfsFileHandle};
use kiseki_gateway::pnfs_ds_server::{default_now_ms, serve_ds_listener, DsContext};
use kiseki_gateway::s3_identity::NotGiven;
use kiseki_transport::nfs_pass::{ShownPass, NFS_PASS};
use lists::{entry, makes, person, who, Cluster, Kept, ALL_OF_IT, NS};
use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use tls_client::{answer, call, certificate, done, of_the_tenant, send, words};
use tls_client::{Authority, AUTH_SYS, NFS, TENANT};
use tokio::io::AsyncReadExt as _;
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

const MOUNT: u32 = 100_005;
const OK: u32 = 0;
const ACCES: u32 = 13;
const JUKEBOX: u32 = 10_008;
const DELAY: u32 = 10_008;

fn seconds() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap().as_secs()
}

/// A pass is the name of whom it is for. It counts as `now` says.
struct Names {
    now: Mutex<Result<u64, NoPass>>,
    tenant: OrgId,
}

#[async_trait::async_trait]
impl Passes for Names {
    async fn judge(&self, tenant: OrgId, shown: &ShownPass) -> Result<(Requester, u64), NoPass> {
        assert_eq!(tenant, TENANT);
        if shown.pass == "stranger" {
            return Err(NoPass::Over);
        }
        let until = *self.now.lock().unwrap();
        let identity = person(&shown.pass).identity().unwrap().clone();
        Ok((Requester::identified(self.tenant, identity), until?))
    }

    async fn give(
        &self,
        _: OrgId,
        _: &str,
        _: [u8; 32],
        _: Option<u64>,
    ) -> Result<GivenPass, NotGiven> {
        Err(NotGiven::Refused)
    }
}

/// A server on whose files alice may do things, and nobody else.
struct There {
    authority: Authority,
    gw: Arc<InMemoryGateway>,
    passes: Arc<Names>,
    /// One that alice made, `there`.
    file: CompositionId,
    nfs: SocketAddr,
    data: SocketAddr,
}

const MAC: [u8; 32] = [7; 32];

impl There {
    async fn new() -> Self {
        let alices = Entry {
            rights: Rights::of(&[Right::Read, Right::Write, Right::List]),
            ..entry(who("alice"), Right::Read, ALL_OF_IT)
        };
        let list = vec![makes("alice"), makes("bob"), alices];
        let gw = Cluster::new().live(&Kept::stored(list));
        let gw = Arc::new(gw);
        let file = lists::write(&gw, &person("alice"), "there", None).await;
        let file = file.unwrap();
        let authority = Authority::new();
        let passes = Arc::new(Names {
            now: Mutex::new(Ok(seconds() + 3600)),
            tenant: TENANT,
        });
        let tls = NfsTls {
            config: Arc::clone(&authority.server),
            passes: Arc::clone(&passes) as _,
        };
        let (nfs, data) = serve(&gw, tls);
        Self {
            authority,
            gw,
            passes,
            file,
            nfs,
            data,
        }
    }

    fn pass_of(&self, name: &str) -> ClientConfig {
        self.authority
            .own(&certificate(&[&format!("{NFS_PASS}{name}")]))
    }

    fn counts(&self, now: Result<u64, NoPass>) {
        *self.passes.now.lock().unwrap() = now;
    }

    async fn is_there(&self, name: &str) -> bool {
        self.gw.posix_read_floor(NS).await.unwrap();
        let files = NfsGateway::new(Arc::clone(&self.gw));
        let nfs = NfsContext::new(files, person("alice"), NS);
        nfs.lookup_by_name(name).await.unwrap().is_some()
    }
}

/// The metadata server and the data server.
fn serve(gw: &Arc<InMemoryGateway>, tls: NfsTls) -> (SocketAddr, SocketAddr) {
    let listen = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (nfs, data) = (listen(), listen());
    let addresses = (nfs.local_addr().unwrap(), data.local_addr().unwrap());
    let files = NfsGateway::new(Arc::clone(gw));
    let some = Some(tls.clone());
    tokio::spawn(serve_nfs_listener(
        nfs,
        files,
        TENANT,
        NS,
        vec![],
        None,
        some,
    ));
    let ds = DsContext {
        tenant_id: TENANT,
        gateway: Arc::clone(gw),
        mac_key: PnfsFhMacKey::from_bytes(MAC),
        stripe_size_bytes: 1 << 20,
        rt: tokio::runtime::Handle::current(),
        now_ms: Arc::new(default_now_ms),
        mds_layout_manager: None,
    };
    tokio::spawn(serve_ds_listener(data, Arc::new(ds), None, Some(tls)));
    addresses
}

type Stream = TlsStream<TcpStream>;

async fn connect(address: SocketAddr, client: ClientConfig) -> Stream {
    let stream = TcpStream::connect(address).await.unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let tls = tokio_rustls::TlsConnector::from(Arc::new(client));
    tls.connect(name, stream).await.unwrap()
}

async fn asks(stream: &mut Stream, message: &[u8]) -> Vec<u8> {
    send(stream, message).await;
    answer(stream).await.unwrap()
}

/// CREATE of `NFSv3` in the namespace's root.
async fn create(stream: &mut Stream, name: &str) -> u32 {
    let mut path = XdrWriter::new();
    path.write_string("/default");
    let mount = call(AUTH_SYS, MOUNT, 3, 1, &path.into_bytes());
    let root = asks(stream, &mount).await;
    let root = XdrReader::new(&root[24..]).read_opaque().unwrap();
    let got = asks(stream, &creates(&root, name)).await;
    XdrReader::new(&got[20..]).read_u32().unwrap()
}

fn creates(root: &[u8], name: &str) -> Vec<u8> {
    let mut w = XdrWriter::new();
    w.write_opaque(root);
    w.write_string(name);
    for word in [0; 7] {
        w.write_u32(word); // Unchecked, and nothing is set.
    }
    call(AUTH_SYS, NFS, 3, 8, &w.into_bytes())
}

/// The connection ends as TLS and TCP have it end, and says nothing more. How long it took.
async fn ends(stream: &mut Stream) -> Duration {
    let begin = Instant::now();
    let mut rest = Vec::new();
    let read = stream.read_to_end(&mut rest);
    let read = tokio::time::timeout(Duration::from_secs(10), read).await;
    // rustls tells an end without `close_notify` apart, as an error.
    assert_eq!(read.unwrap().unwrap(), 0);
    begin.elapsed()
}

const SOON: Duration = Duration::from_secs(4);

/// `I-Acc1`: what is asked with a pass is asked by whom it names, by the metadata server and
/// by the data server. The certificate of a machine of the tenant names nobody.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_is_whom_its_pass_names() {
    let there = There::new().await;
    let machine = there.authority.signed(&of_the_tenant());
    let clients = [
        ("alice", there.pass_of("alice"), OK),
        ("carol", there.pass_of("carol"), ACCES),
        ("machine", machine, ACCES),
    ];
    for (name, client, want) in clients {
        let mut stream = connect(there.nfs, client.clone()).await;
        assert_eq!(create(&mut stream, name).await, want, "{name}");
        assert_eq!(there.is_there(name).await, want == OK, "{name}");
        let mut stream = connect(there.data, client).await;
        assert_eq!(read(&there, &mut stream).await, want, "{name}");
    }
}

/// A call of `NFSv3` by the user whom the client's machine calls `uid`.
fn by_user(uid: u32, procedure: u32, args: &[u8]) -> Vec<u8> {
    let user = words(&[0, 0, uid, 0, 0]);
    let mut call = words(&[9, 0, 2, NFS, 3, procedure, AUTH_SYS, 20]);
    for more in [&user[..], &words(&[0, 0]), args] {
        call.extend(more);
    }
    call
}

/// `I-Acc7`: over `NFSv3` a client's own files are shown to it as its own, by the number of
/// the first user who is not root, and what is another identity's never is.
#[tokio::test(flavor = "multi_thread")]
async fn a_clients_own_files_have_its_users_number() {
    const NOBODY: u32 = 65534;
    const PERM: u32 = 1;
    let there = There::new().await;
    let handle = |file: CompositionId| {
        let mut w = XdrWriter::new();
        w.write_opaque(&kiseki_gateway::nfs_ops::file_handle(file));
        w.into_bytes()
    };
    let bobs = lists::write(&there.gw, &person("bob"), "bobs", None).await;
    let (own, bobs) = (handle(there.file), handle(bobs.unwrap()));
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    let users = [
        (0, &own, 0),
        (1000, &own, 1000),
        (1000, &bobs, NOBODY),
        (0, &own, 1000),
        (2000, &own, 1000),
        (0, &bobs, NOBODY),
    ];
    for (uid, file, shown) in users {
        let got = asks(&mut stream, &by_user(uid, 1, file)).await;
        // After the status: type, mode, nlink, uid.
        assert_eq!(got[20..24], words(&[OK]), "{uid}");
        assert_eq!(got[36..40], words(&[shown]), "{uid}");
    }
    // To "give" it to whom it is shown as changes nothing, so it is no error.
    for (uid, want) in [(1000, OK), (0, PERM), (NOBODY, PERM)] {
        let owner = words(&[0, 1, uid, 0, 0, 0, 0, 0]);
        let asked = by_user(1000, 2, &[own.clone(), owner].concat());
        assert_eq!(asks(&mut stream, &asked).await[20..24], words(&[want]));
    }
}

/// READ of [`There::file`] from the data server.
async fn read(there: &There, stream: &mut Stream) -> u32 {
    let mac = PnfsFhMacKey::from_bytes(MAC);
    let until = default_now_ms() + 60_000;
    let handle = PnfsFileHandle::issue(&mac, TENANT, NS, there.file, 0, until);
    let mut w = XdrWriter::new();
    for word in [0, 1, 2, 22] {
        w.write_u32(word); // Tag, minor version, operations, PUTFH.
    }
    w.write_opaque(&handle.encode());
    w.write_u32(25); // READ
    w.write_opaque_fixed(&[0; 16]);
    w.write_u64(0);
    w.write_u32(4096);
    let got = asks(stream, &call(AUTH_SYS, NFS, 4, 1, &w.into_bytes())).await;
    XdrReader::new(&got[20..]).read_u32().unwrap()
}

/// `I-Acc9`: a pass that does not count any more does nothing more. The client has the time
/// not to come again at once, and hears an end, and no error.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_that_is_over_does_nothing_more() {
    let there = There::new().await;
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    assert_eq!(create(&mut stream, "before").await, OK);
    there.counts(Err(NoPass::Over));
    let root = [0; 32];
    send(&mut stream, &creates(&root, "after")).await;
    // One that comes with it is over at once, and is not asked anything.
    let mut new = connect(there.data, there.pass_of("alice")).await;
    let (old, new) = tokio::join!(ends(&mut stream), ends(&mut new));
    for took in [old, new] {
        assert!((SOON..Duration::from_secs(8)).contains(&took), "{took:?}");
    }
    assert!(there.is_there("before").await && !there.is_there("after").await);
}

/// Without word from the control plane or the keyserver a call waits, and the connection is
/// not to blame.
#[tokio::test(flavor = "multi_thread")]
async fn who_cannot_be_judged_now_asks_later() {
    let there = There::new().await;
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    assert_eq!(create(&mut stream, "before").await, OK);
    there.counts(Err(NoPass::Unavailable));
    assert_eq!(create(&mut stream, "during").await, JUKEBOX);
    // An operation has its place in the answer.
    let rootfh = words(&[0, 1, 1, 24]);
    let got = asks(&mut stream, &call(AUTH_SYS, NFS, 4, 1, &rootfh)).await;
    assert_eq!(got[20..], words(&[DELAY, 0, 1, 24, DELAY]));
    assert!(!there.is_there("during").await);
    let mut data = connect(there.data, there.pass_of("alice")).await;
    assert_eq!(read(&there, &mut data).await, DELAY);
    assert_eq!(asks(&mut stream, &call(0, NFS, 4, 0, &[])).await, done());
    there.counts(Ok(seconds() + 3600));
    assert_eq!(create(&mut stream, "after").await, OK);
    assert_eq!(read(&there, &mut data).await, OK);
}

/// In the last minute of a pass the connection ends while nothing is asked, so that the next
/// one shows the one that came after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_ends_before_its_pass() {
    let there = There::new().await;
    there.counts(Ok(seconds() + 62));
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    assert_eq!(create(&mut stream, "before").await, OK);
    assert!(ends(&mut stream).await < SOON);
    // One that comes in that minute has it.
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    assert_eq!(create(&mut stream, "after").await, OK);
    let quiet = tokio::time::timeout(Duration::from_secs(2), answer(&mut stream));
    assert!(quiet.await.is_err());
    assert_eq!(create(&mut stream, "still").await, OK);
}

/// Whatever is asked, or nothing: a connection is not there any more after its pass.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_goes_on_after_a_pass() {
    let there = There::new().await;
    let null = call(0, NFS, 3, 0, &[]);
    for asks_on in [false, true] {
        there.counts(Ok(seconds() + 3));
        let mut stream = connect(there.nfs, there.pass_of("alice")).await;
        assert_eq!(asks(&mut stream, &null).await, done());
        let begin = Instant::now();
        while asks_on && begin.elapsed() < Duration::from_secs(9) {
            send(&mut stream, &null).await;
            if answer(&mut stream).await.is_none() {
                break;
            }
        }
        let mut rest = Vec::new();
        let rest = stream.read_to_end(&mut rest);
        let rest = tokio::time::timeout(Duration::from_secs(9), rest).await;
        assert_eq!(rest.unwrap().unwrap(), 0);
        let took = begin.elapsed().as_secs();
        assert!((1..9).contains(&took), "{asks_on}: {took}");
    }
}

/// Anybody can come as far as to be judged: so many of an address are looked at together, and
/// so many refused ones wait. Others of the address are served all the same.
#[tokio::test(flavor = "multi_thread")]
async fn strangers_hold_so_many_connections_and_no_more() {
    const PLACES: usize = 64;
    let there = There::new().await;
    let stranger = there.pass_of("stranger");
    let mut waits = Vec::new();
    for _ in 0..PLACES {
        waits.push(connect(there.nfs, stranger.clone()).await);
    }
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    assert_eq!(create(&mut stream, "alice").await, OK);
    // Further strangers do not wait.
    for _ in 0..4 {
        let mut stream = connect(there.nfs, stranger.clone()).await;
        assert!(ends(&mut stream).await < Duration::from_secs(1));
    }
    for stream in &mut waits {
        assert!(ends(stream).await < SOON * 2);
    }

    // Nobody can be judged. What is open already is told so.
    there.counts(Err(NoPass::Unavailable));
    let mut unjudged = Vec::new();
    for _ in 0..PLACES {
        unjudged.push(connect(there.nfs, there.pass_of("alice")).await);
    }
    assert_eq!(create(&mut stream, "alice").await, JUKEBOX);
    let further = TcpStream::connect(there.nfs).await.unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let tls = tokio_rustls::TlsConnector::from(Arc::new(there.pass_of("alice")));
    let further = tokio::time::timeout(Duration::from_secs(9), tls.connect(name, further)).await;
    assert!(further.unwrap().is_err(), "it has found a place");
    // They have one until they are judged.
    there.counts(Ok(seconds() + 3600));
    for (n, stream) in unjudged.iter_mut().enumerate() {
        assert_eq!(create(stream, &format!("later-{n}")).await, OK);
    }
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    assert_eq!(create(&mut stream, "last").await, OK);
}

/// What still arrives after the end was said does not break the connection off: an answer
/// could be lost to that.
#[tokio::test(flavor = "multi_thread")]
async fn what_arrives_after_the_end_is_read() {
    let there = There::new().await;
    there.counts(Ok(seconds() + 62));
    let mut stream = connect(there.nfs, there.pass_of("alice")).await;
    assert_eq!(create(&mut stream, "before").await, OK);
    ends(&mut stream).await;
    for _ in 0..4 {
        send(&mut stream, &creates(&[0; 32], "after")).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A certificate is of no use to whoever has read it, without its key.
#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_without_its_key_is_nobodys() {
    let there = There::new().await;
    let certificate = certificate(&[&format!("{NFS_PASS}alice")]);
    let (own, stolen) = (rcgen::KeyPair::generate(), rcgen::KeyPair::generate());
    let (own, stolen) = (own.unwrap(), stolen.unwrap());
    let certificate = certificate.self_signed(&own).unwrap();
    for (key, want) in [(&own, Some(OK)), (&stolen, None)] {
        let key = rustls::pki_types::PrivateKeyDer::try_from(key.serialize_der()).unwrap();
        let key = rustls::crypto::aws_lc_rs::sign::any_supported_type(&key).unwrap();
        // The client's own library does not look whether they belong together.
        let shown = rustls::sign::CertifiedKey::new(vec![certificate.der().clone()], key);
        let mut client = there.pass_of("alice");
        client.client_auth_cert_resolver = Arc::new(rustls::sign::SingleCertAndKey::from(shown));
        let mut stream = connect(there.nfs, client).await;
        send(&mut stream, &call(0, NFS, 3, 0, &[])).await;
        assert_eq!(answer(&mut stream).await.is_some(), want.is_some());
    }
}

/// The certificate of a machine counts no longer than it says.
#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_is_over_when_it_says() {
    let there = There::new().await;
    let mut certificate = of_the_tenant();
    let until = SystemTime::now() + Duration::from_secs(2);
    certificate.not_after = until.into();
    let mut stream = connect(there.nfs, there.authority.signed(&certificate)).await;
    assert_eq!(create(&mut stream, "machine").await, ACCES);
    assert!(ends(&mut stream).await < SOON);
    // One that is over is refused in the handshake.
    let mut stream = connect(there.nfs, there.authority.signed(&certificate)).await;
    assert!(stream.read_u8().await.is_err());
}

/// A pass that is not one, or of another tenant, or on a node that knows no providers, is
/// never served as somebody without a name.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_that_does_not_count_is_not_overlooked() {
    let there = There::new().await;
    let pass = format!("{NFS_PASS}alice");
    let tenant = format!("spiffe://kiseki/tenant/{}", TENANT.0);
    // The handshake refuses these. With TLS 1.3 a client hears of it when it reads.
    let own = |uris: &[&str]| there.authority.own(&certificate(uris));
    for client in [
        there.authority.signed(&certificate(&[&pass, &tenant])),
        own(&[&pass, &pass]),
        own(&["kiseki:nfs:v2:alice"]),
        own(&[&tenant]),
        own(&[]),
    ] {
        for address in [there.nfs, there.data] {
            let mut stream = connect(address, client.clone()).await;
            assert!(stream.read_u8().await.is_err());
        }
    }
    let config = Arc::clone(&there.authority.server);
    let other = OrgId(uuid::Uuid::from_u128(8));
    let elsewhere = Names {
        now: Mutex::new(Ok(seconds() + 3600)),
        tenant: other,
    };
    let judges: [Arc<dyn Passes>; 2] = [Arc::new(NoPasses), Arc::new(elsewhere)];
    for passes in judges {
        let config = Arc::clone(&config);
        let (nfs, _) = serve(&there.gw, NfsTls { config, passes });
        let mut stream = connect(nfs, there.pass_of("alice")).await;
        send(&mut stream, &creates(&[0; 32], "alice")).await;
        assert!(ends(&mut stream).await > SOON);
    }
}
