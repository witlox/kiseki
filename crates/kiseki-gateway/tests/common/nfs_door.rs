//! Listeners of NFS with TLS, for the files of a tenant in which alice may do things.
#![allow(dead_code)] // Each test file uses a part of it

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kiseki_common::ids::{CompositionId, OrgId};
use kiseki_common::rights::{Entry, Requester, Right, Rights, Who};
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs_gss::Gss;
use kiseki_gateway::nfs_ops::NfsContext;
use kiseki_gateway::nfs_pass::{GivenPass, NfsTls, NoPass, Passes};
use kiseki_gateway::nfs_server::serve_nfs_listener;
use kiseki_gateway::nfs_xdr::{XdrReader, XdrWriter};
use kiseki_gateway::ops::GatewayOps as _;
use kiseki_gateway::pnfs::{PnfsFhMacKey, PnfsFileHandle};
use kiseki_gateway::pnfs_ds_server::{default_now_ms, serve_ds_listener, DsContext};
use kiseki_gateway::s3_identity::NotGiven;
use kiseki_transport::nfs_pass::{ShownPass, NFS_PASS};
use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use tokio::io::AsyncReadExt as _;
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

use super::lists::{self, entry, makes, person, who, Cluster, Kept, ALL_OF_IT, NS};
use super::tls_client::{answer, call, certificate, send, words};
use super::tls_client::{Authority, AUTH_SYS, NFS, TENANT};

pub const MOUNT: u32 = 100_005;
pub const OK: u32 = 0;
pub const ACCES: u32 = 13;
pub const JUKEBOX: u32 = 10_008;
pub const DELAY: u32 = 10_008;

pub fn seconds() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap().as_secs()
}

/// Somebody who is in [`TEAM`], as their pass says.
pub const MEMBER: &str = "member";
/// Whoever is in this group may make files.
const TEAM: &str = "team";

/// A pass is the name of whom it is for. It counts as `now` says.
pub struct Names {
    pub now: Mutex<Result<u64, NoPass>>,
    pub tenant: OrgId,
}

#[async_trait::async_trait]
impl Passes for Names {
    async fn judge(&self, tenant: OrgId, shown: &ShownPass) -> Result<(Requester, u64), NoPass> {
        assert_eq!(tenant, TENANT);
        if shown.pass == "stranger" {
            return Err(NoPass::Over);
        }
        let until = *self.now.lock().unwrap();
        let mut identity = person(&shown.pass).identity().unwrap().clone();
        if shown.pass == MEMBER {
            identity.groups = vec![TEAM.to_owned()].into();
        }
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
pub struct There {
    pub authority: Authority,
    pub gw: Arc<InMemoryGateway>,
    pub passes: Arc<Names>,
    /// One that alice made, `there`.
    pub file: CompositionId,
    pub nfs: SocketAddr,
    pub data: SocketAddr,
}

pub const MAC: [u8; 32] = [7; 32];

impl There {
    pub async fn new() -> Self {
        Self::with(None).await
    }

    /// One that takes tickets by `gss`.
    pub async fn with(gss: Option<Arc<Gss>>) -> Self {
        let alices = Entry {
            rights: Rights::of(&[Right::Read, Right::Write, Right::List]),
            ..entry(who("alice"), Right::Read, ALL_OF_IT)
        };
        let team = Who::Group {
            issuer: "https://login.example".into(),
            name: TEAM.into(),
        };
        let team = Entry {
            who: team,
            ..makes("bob")
        };
        let list = vec![makes("alice"), makes("bob"), team, alices];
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
            gss,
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

    pub fn pass_of(&self, name: &str) -> ClientConfig {
        self.authority
            .own(&certificate(&[&format!("{NFS_PASS}{name}")]))
    }

    pub fn counts(&self, now: Result<u64, NoPass>) {
        *self.passes.now.lock().unwrap() = now;
    }

    pub async fn is_there(&self, name: &str) -> bool {
        self.gw.posix_read_floor(NS).await.unwrap();
        let files = NfsGateway::new(Arc::clone(&self.gw));
        let nfs = NfsContext::new(files, person("alice"), NS);
        nfs.lookup_by_name(name).await.unwrap().is_some()
    }
}

/// The metadata server and the data server.
pub fn serve(gw: &Arc<InMemoryGateway>, tls: NfsTls) -> (SocketAddr, SocketAddr) {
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
        recording: None,
    };
    tokio::spawn(serve_ds_listener(data, Arc::new(ds), None, Some(tls)));
    addresses
}

pub type Stream = TlsStream<TcpStream>;

pub async fn connect(address: SocketAddr, client: ClientConfig) -> Stream {
    let stream = TcpStream::connect(address).await.unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let tls = tokio_rustls::TlsConnector::from(Arc::new(client));
    tls.connect(name, stream).await.unwrap()
}

pub async fn asks(stream: &mut Stream, message: &[u8]) -> Vec<u8> {
    send(stream, message).await;
    answer(stream).await.unwrap()
}

/// CREATE of `NFSv3` in the namespace's root.
pub async fn create(stream: &mut Stream, name: &str) -> u32 {
    let mut path = XdrWriter::new();
    path.write_string("/default");
    let mount = call(AUTH_SYS, MOUNT, 3, 1, &path.into_bytes());
    let root = asks(stream, &mount).await;
    let root = XdrReader::new(&root[24..]).read_opaque().unwrap();
    let got = asks(stream, &creates(&root, name)).await;
    XdrReader::new(&got[20..]).read_u32().unwrap()
}

pub fn creates(root: &[u8], name: &str) -> Vec<u8> {
    let mut w = XdrWriter::new();
    w.write_opaque(root);
    w.write_string(name);
    for word in [0; 7] {
        w.write_u32(word); // Unchecked, and nothing is set.
    }
    call(AUTH_SYS, NFS, 3, 8, &w.into_bytes())
}

/// The connection ends as TLS and TCP have it end, and says nothing more. How long it took.
pub async fn ends(stream: &mut Stream) -> Duration {
    let begin = Instant::now();
    let mut rest = Vec::new();
    let read = stream.read_to_end(&mut rest);
    let read = tokio::time::timeout(Duration::from_secs(10), read).await;
    // rustls tells an end without `close_notify` apart, as an error.
    assert_eq!(read.unwrap().unwrap(), 0);
    begin.elapsed()
}

pub const SOON: Duration = Duration::from_secs(4);

/// A call of `NFSv3` by the user whom the client's machine calls `uid`.
pub fn by_user(uid: u32, procedure: u32, args: &[u8]) -> Vec<u8> {
    let user = words(&[0, 0, uid, 0, 0]);
    let mut call = words(&[9, 0, 2, NFS, 3, procedure, AUTH_SYS, 20]);
    for more in [&user[..], &words(&[0, 0]), args] {
        call.extend(more);
    }
    call
}

/// READ of [`There::file`] from the data server.
pub async fn read(there: &There, stream: &mut Stream) -> u32 {
    let got = asks(stream, &read_call(there)).await;
    XdrReader::new(&got[20..]).read_u32().unwrap()
}

pub fn read_call(there: &There) -> Vec<u8> {
    read_call_by(there, MAC)
}

/// The same with a handle that was made with another key, if `mac` is one.
pub fn read_call_by(there: &There, mac: [u8; 32]) -> Vec<u8> {
    let mac = PnfsFhMacKey::from_bytes(mac);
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
    call(AUTH_SYS, NFS, 4, 1, &w.into_bytes())
}
