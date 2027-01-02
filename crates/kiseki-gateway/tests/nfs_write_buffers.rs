//! What a client writes over `NFSv3` and `NFSv4` is what the file holds
//! afterwards, whatever was in it before. Every request goes over the wire
//! format.
#![allow(clippy::unwrap_used)]

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // `apply` is for tests whose log is a spy
mod hydrate;
#[path = "common/nodes.rs"]
mod nodes;
#[path = "common/session.rs"]
mod session;

#[path = "common/who.rs"]
mod who;
use kiseki_common::rights::Requester;
use who::unidentified;

use kiseki_chunk::store::ChunkStore;
use kiseki_chunk::{AsyncChunkOps, ChunkError};
use kiseki_chunk_cluster::ec::EcStrategy;
use kiseki_common::ids::{ChunkId, NamespaceId, NodeId, OrgId, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::node::NamedChange;
use kiseki_composition::{CompositionHydrator, HydratorRegistry};
use kiseki_crypto::envelope::Envelope;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs3_server::handle_nfs3_first_message;
use kiseki_gateway::nfs4_server::SessionManager;
use kiseki_gateway::nfs_ops::{CreateHow, FileType, NfsContext};
use kiseki_gateway::nfs_xdr::{RpcCallHeader, XdrReader, XdrWriter};
use kiseki_gateway::ops::WriteRequest;
use kiseki_gateway::ops::{FileRef, GatewayOps as _, ReadRequest, ReadSurface, Sends, Tells};
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::LogOps;
use kiseki_log::MemShardStore;
use nodes::Nodes;
use session::in_session;

type Fh = [u8; 32];
type Ctx = NfsContext<Arc<InMemoryGateway>>;

const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(1));
const SHARD: ShardId = ShardId(uuid::Uuid::from_u128(1));
const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));

const OK: u32 = 0;
const EXIST: u32 = 17;
const FBIG: u32 = 27;
const STALE: u32 = 70;
const DELAY: u32 = 10008;

/// Chunks that can be told to take a while to arrive after they were read, and
/// a disk that can be told to be full.
struct Chunks {
    inner: Arc<dyn AsyncChunkOps>,
    slow: bool,
    full: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl AsyncChunkOps for Chunks {
    async fn read_chunk(&self, id: &ChunkId, len: Option<u64>) -> Result<Envelope, ChunkError> {
        let chunk = self.inner.read_chunk(id, len).await;
        if self.slow {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        chunk
    }
    async fn write_chunk(&self, envelope: Envelope, pool: &str) -> Result<bool, ChunkError> {
        if self.full.load(SeqCst) {
            return Err(ChunkError::Io("full".into()));
        }
        self.inner.write_chunk(envelope, pool).await
    }
    async fn increment_refcount(&self, id: &ChunkId) -> Result<u64, ChunkError> {
        self.inner.increment_refcount(id).await
    }
    async fn try_increment_if_exists(&self, id: &ChunkId) -> Result<Option<u64>, ChunkError> {
        self.inner.try_increment_if_exists(id).await
    }
    async fn decrement_refcount(&self, id: &ChunkId) -> Result<u64, ChunkError> {
        self.inner.decrement_refcount(id).await
    }
    async fn set_retention_hold(&self, id: &ChunkId, name: &str) -> Result<(), ChunkError> {
        self.inner.set_retention_hold(id, name).await
    }
    async fn release_retention_hold(&self, id: &ChunkId, name: &str) -> Result<(), ChunkError> {
        self.inner.release_retention_hold(id, name).await
    }
    async fn gc(&self) -> u64 {
        self.inner.gc().await
    }
    async fn refcount(&self, id: &ChunkId) -> Result<u64, ChunkError> {
        self.inner.refcount(id).await
    }
}

fn gateway() -> Arc<InMemoryGateway> {
    gateway_over(kiseki_chunk::arc_async(ChunkStore::new()))
}

/// A gateway, and the switch that fills its disk.
fn gateway_with_disk(slow: bool) -> (Arc<InMemoryGateway>, Arc<AtomicBool>) {
    let full = Arc::new(AtomicBool::new(false));
    let chunks = Chunks {
        inner: kiseki_chunk::arc_async(ChunkStore::new()),
        slow,
        full: Arc::clone(&full),
    };
    (gateway_over(Arc::new(chunks)), full)
}

fn gateway_over(chunks: Arc<dyn AsyncChunkOps>) -> Arc<InMemoryGateway> {
    let log = Arc::new(MemShardStore::new());
    log.create_shard(SHARD, TENANT, NodeId(1), ShardConfig::default());
    gateway_on(&log, chunks)
}

/// The gateway of one server. Servers that share the log each have their own
/// store, which is behind until its hydrator follows.
fn gateway_on(log: &Arc<MemShardStore>, chunks: Arc<dyn AsyncChunkOps>) -> Arc<InMemoryGateway> {
    let gw = gateway_behind(log, chunks);
    follow(&gw, log);
    gw
}

/// The hydrator of `gw`'s store follows the log from here on.
fn follow(gw: &Arc<InMemoryGateway>, log: &Arc<MemShardStore>) {
    HydratorRegistry::new(gw.compositions_handle(), Arc::clone(log) as _, None)
        .with_name_keys(hydrate::tenant_keys())
        .register(SHARD);
}

/// [`gateway_on`] without a hydrator.
fn gateway_behind(
    log: &Arc<MemShardStore>,
    chunks: Arc<dyn AsyncChunkOps>,
) -> Arc<InMemoryGateway> {
    // As in the server: every write goes through a log, and the hydrator
    // applies it.
    let store = CompositionStore::new().with_log(Arc::clone(log) as Arc<dyn LogOps + Send + Sync>);
    store.add_namespace(kiseki_composition::namespace::Namespace {
        id: NS,
        tenant_id: TENANT,
        shard_id: SHARD,
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });
    let key = SystemMasterKey::new([0; 32], KeyEpoch(1));
    let gw = InMemoryGateway::new(store, chunks, key).with_tenant_keys(hydrate::tenant_keys());
    Arc::new(gw)
}

fn node(gw: &Arc<InMemoryGateway>) -> Ctx {
    NfsContext::new(
        NfsGateway::new(Arc::clone(gw)),
        Requester::unidentified(TENANT),
        NS,
    )
}

fn args(write: impl FnOnce(&mut XdrWriter)) -> Vec<u8> {
    let mut w = XdrWriter::new();
    write(&mut w);
    w.into_bytes()
}

/// An RPC call with no credentials.
fn call(version: u32, procedure: u32, body: &[u8]) -> (RpcCallHeader, Vec<u8>) {
    let mut bytes = args(|w| {
        for word in [7, 0, 2, 100_003, version, procedure, 0, 0, 0, 0] {
            w.write_u32(word);
        }
    });
    bytes.extend_from_slice(body);
    let header = RpcCallHeader::decode(&mut XdrReader::new(&bytes)).unwrap();
    (header, bytes)
}

/// The client side of one protocol version.
enum Client<'a> {
    V3(&'a Ctx),
    V4(&'a Ctx, Box<SessionManager>),
}

/// How a file is opened for writing.
#[derive(Clone, Copy)]
enum Create {
    Unchecked(Option<u64>),
    Guarded,
}

impl Client<'_> {
    fn both(ctx: &Ctx) -> [Client<'_>; 2] {
        [Client::V3(ctx), Client::V4(ctx, Box::default())]
    }

    fn ctx(&self) -> &Ctx {
        match self {
            Client::V3(ctx) | Client::V4(ctx, _) => ctx,
        }
    }

    async fn v3(ctx: &Ctx, procedure: u32, body: Vec<u8>) -> Vec<u8> {
        let (header, bytes) = call(3, procedure, &body);
        handle_nfs3_first_message(&header, &bytes, ctx).await[24..].to_vec()
    }

    /// One COMPOUND; the reply from its status on.
    async fn v4(ctx: &Ctx, s: &SessionManager, ops: &[(u32, Vec<u8>)]) -> Vec<u8> {
        let mut body = args(|w| {
            w.write_opaque(&[]); // tag
            w.write_u32(1); // minor version
            w.write_u32(u32::try_from(ops.len()).unwrap());
        });
        for (code, op) in ops {
            body.extend_from_slice(&code.to_be_bytes());
            body.extend_from_slice(op);
        }
        in_session(&body, ctx, s).await[24..].to_vec()
    }

    async fn on(ctx: &Ctx, s: &SessionManager, fh: &Fh, code: u32, op: Vec<u8>) -> Vec<u8> {
        Self::v4(ctx, s, &[(22, args(|w| w.write_opaque(fh))), (code, op)]).await
    }

    /// Open `name` and create it if need be. The status, and the handle.
    async fn create(&self, name: &str, how: Create) -> (u32, Option<Fh>) {
        let root = self.ctx().handles.root_handle();
        self.create_in(&root, name, how).await
    }

    async fn create_in(&self, dir: &Fh, name: &str, how: Create) -> (u32, Option<Fh>) {
        match self {
            Client::V3(ctx) => {
                let body = args(|w| {
                    w.write_opaque(dir);
                    w.write_string(name);
                    w.write_u32(u32::from(matches!(how, Create::Guarded)));
                    (0..3).for_each(|_| w.write_bool(false)); // mode, uid, gid
                    match how {
                        Create::Unchecked(Some(size)) => {
                            w.write_bool(true);
                            w.write_u64(size);
                        }
                        _ => w.write_bool(false),
                    }
                    w.write_u32(0); // atime
                    w.write_u32(0); // mtime
                });
                let reply = Self::v3(ctx, 8, body).await;
                let mut r = XdrReader::new(&reply);
                let status = r.read_u32().unwrap();
                if status != OK {
                    return (status, None);
                }
                assert!(r.read_bool().unwrap());
                (status, r.read_opaque().unwrap().try_into().ok())
            }
            Client::V4(ctx, s) => {
                let open = args(|w| {
                    w.write_u32(0); // seqid
                    w.write_u32(3); // share access: both
                    w.write_u32(0); // share deny
                    w.write_u64(1); // client id
                    w.write_opaque(b"owner");
                    w.write_u32(1); // OPEN4_CREATE
                    w.write_u32(u32::from(matches!(how, Create::Guarded)));
                    if let Create::Unchecked(Some(size)) = how {
                        w.write_u32(1);
                        w.write_u32(1 << 4); // FATTR4_SIZE
                        w.write_opaque(&size.to_be_bytes());
                    } else {
                        w.write_u32(0);
                        w.write_opaque(&[]);
                    }
                    w.write_u32(0); // CLAIM_NULL
                    w.write_string(name);
                });
                let dir = args(|w| w.write_opaque(dir));
                let ops = [(22, dir), (18, open), (10, Vec::new())];
                let reply = Self::v4(ctx, s, &ops).await;
                let status = u32::from_be_bytes(reply[..4].try_into().unwrap());
                if status == OK {
                    // After the COMPOUND header and PUTFH: OPEN and its
                    // status, stateid, change_info4, rflags, attrset.
                    let size_set = matches!(how, Create::Unchecked(Some(_)));
                    let set: &[u8] = if size_set {
                        &[0, 0, 0, 1, 0, 0, 0, 16]
                    } else {
                        &[0; 4]
                    };
                    assert!(reply[68..].starts_with(set), "attrset");
                }
                let fh = (status == OK).then(|| reply[reply.len() - 32..].try_into().unwrap());
                (status, fh)
            }
        }
    }

    async fn open(&self, name: &str) -> Fh {
        let (status, fh) = self.create(name, Create::Unchecked(None)).await;
        assert_eq!(status, OK);
        fh.unwrap()
    }

    /// The status, and the `committed` field and verifier of a good answer.
    async fn write(&self, fh: &Fh, offset: u64, data: &[u8]) -> (u32, Vec<u8>) {
        self.write_as(fh, offset, data, 0).await
    }

    async fn write_as(&self, fh: &Fh, offset: u64, data: &[u8], stable: u32) -> (u32, Vec<u8>) {
        match self {
            Client::V3(ctx) => {
                let body = args(|w| {
                    w.write_opaque(fh);
                    w.write_u64(offset);
                    w.write_u32(u32::try_from(data.len()).unwrap());
                    w.write_u32(stable);
                    w.write_opaque(data);
                });
                Self::status_and_tail(&Self::v3(ctx, 7, body).await, 12)
            }
            Client::V4(ctx, s) => {
                let op = args(|w| {
                    w.write_opaque_fixed(&[0; 16]); // stateid
                    w.write_u64(offset);
                    w.write_u32(stable);
                    w.write_opaque(data);
                });
                Self::status_and_tail(&Self::on(ctx, s, fh, 38, op).await, 12)
            }
        }
    }

    /// COMMIT; the status, and the verifier of a good answer.
    async fn commit(&self, fh: &Fh) -> (u32, Vec<u8>) {
        match self {
            Client::V3(ctx) => {
                let body = args(|w| {
                    w.write_opaque(fh);
                    w.write_u64(0);
                    w.write_u32(0);
                });
                Self::status_and_tail(&Self::v3(ctx, 21, body).await, 8)
            }
            Client::V4(ctx, s) => {
                let op = args(|w| {
                    w.write_u64(0);
                    w.write_u32(0);
                });
                Self::status_and_tail(&Self::on(ctx, s, fh, 5, op).await, 8)
            }
        }
    }

    async fn set_size(&self, fh: &Fh, size: u64) -> u32 {
        let reply = match self {
            Client::V3(ctx) => {
                let body = args(|w| {
                    w.write_opaque(fh);
                    (0..3).for_each(|_| w.write_bool(false));
                    w.write_bool(true);
                    w.write_u64(size);
                    (0..3).for_each(|_| w.write_u32(0)); // times, guard
                });
                Self::v3(ctx, 2, body).await
            }
            Client::V4(ctx, s) => {
                let op = args(|w| {
                    w.write_opaque_fixed(&[0; 16]);
                    w.write_u32(1);
                    w.write_u32(1 << 4);
                    w.write_opaque(&size.to_be_bytes());
                });
                Self::on(ctx, s, fh, 34, op).await
            }
        };
        u32::from_be_bytes(reply[..4].try_into().unwrap())
    }

    fn status_and_tail(reply: &[u8], tail: usize) -> (u32, Vec<u8>) {
        let status = u32::from_be_bytes(reply[..4].try_into().unwrap());
        // An error is a shorter reply.
        (status, reply[reply.len().saturating_sub(tail)..].to_vec())
    }

    /// Write and COMMIT.
    async fn store(&self, fh: &Fh, offset: u64, data: &[u8]) {
        assert_eq!(self.write(fh, offset, data).await.0, OK);
        assert_eq!(self.commit(fh).await.0, OK);
    }

    /// What another node reads under `name`.
    async fn elsewhere(&self, gw: &Arc<InMemoryGateway>, name: &str) -> Option<Vec<u8>> {
        let other = node(gw);
        other.posix_read_floor().await.unwrap(); // as every request does
        let (fh, attrs) = other.lookup_by_name(name).await.unwrap()?;
        let read = other.read(&fh, 0, 1 << 20).await.unwrap().data;
        assert_eq!(attrs.size, read.len() as u64);
        Some(read)
    }
}

/// A write into a file that has data already changes that part only, through
/// the handle that made the file and through one that was looked up.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_keeps_the_rest_of_the_file() {
    let gw = gateway();
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let name = format!("f{i}");
        let fh = c.open(&name).await;
        c.store(&fh, 0, b"12345678").await;
        c.store(&fh, 8, b"tail").await;
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), b"12345678tail");
        let (found, _) = c.ctx().lookup_by_name(&name).await.unwrap().unwrap();
        c.store(&found, 2, b"xy").await;
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), b"12xy5678tail");
        // The first handle is of the same file.
        c.store(&fh, 0, b"ab").await;
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), b"abxy5678tail");
    }
}

/// A file that is opened twice: neither write is lost, in either order.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_opens_a_file_writes_into_one_buffer() {
    let gw = gateway();
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let name = format!("f{i}");
        let fh = c.open(&name).await;
        c.store(&fh, 0, b"........").await;
        let (found, _) = c.ctx().lookup_by_name(&name).await.unwrap().unwrap();
        assert_eq!(found, fh);
        assert_eq!(c.write(&fh, 0, b"aa").await.0, OK);
        assert_eq!(c.write(&found, 4, b"bb").await.0, OK);
        assert_eq!(c.commit(&fh).await.0, OK);
        assert_eq!(c.commit(&found).await.0, OK);
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), b"aa..bb..");
    }
}

/// Clients that each write their part of one file at the same time.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn writes_at_the_same_time_are_all_kept() {
    let gw = gateway();
    let ctx = Arc::new(node(&gw));
    let c = Client::V3(&ctx);
    for round in 0..30 {
        let name = format!("f{round}");
        let fh = c.open(&name).await;
        c.store(&fh, 0, &[b'.'; 8]).await;
        let mut tasks = tokio::task::JoinSet::new();
        for i in 0..8 {
            let ctx = Arc::clone(&ctx);
            tasks.spawn(async move { Client::V3(&ctx).store(&fh, i, b"x").await });
        }
        tasks.join_all().await;
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), [b'x'; 8]);
    }
}

/// A write that comes while another one loads the file, and stores it, does
/// not start from what the file held before.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_is_not_stored_while_another_write_loads_it() {
    let (gw, _) = gateway_with_disk(true);
    let first = node(&gw);
    first.write_named("f", b"....".to_vec()).await.unwrap();
    let ctx = Arc::new(node(&gw));
    let fh = Client::V3(&ctx).open("f").await;
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..2 {
        let ctx = Arc::clone(&ctx);
        tasks.spawn(async move {
            tokio::time::sleep(Duration::from_millis(50 * i)).await;
            Client::V3(&ctx).store(&fh, i, b"x").await;
        });
    }
    tasks.join_all().await;
    assert_eq!(Client::V3(&ctx).elsewhere(&gw, "f").await.unwrap(), b"xx..");
}

/// Another node stored the file after it was created here.
#[tokio::test(flavor = "multi_thread")]
async fn a_first_write_keeps_what_another_node_stored() {
    let gw = gateway();
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let name = format!("f{i}");
        let fh = c.open(&name).await;
        let other = node(&gw);
        other.write_named(&name, b"theirs".to_vec()).await.unwrap();
        assert_eq!(c.ctx().read(&fh, 0, 9).await.unwrap().data, b"theirs");
        c.store(&fh, 6, b"+ours").await;
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), b"theirs+ours");
    }
}

/// `O_EXCL`: a client that had no answer asks again with the same verifier.
#[tokio::test(flavor = "multi_thread")]
async fn an_exclusive_create_can_be_repeated_by_its_client_only() {
    let ctx = node(&gateway());
    let by = |v| ctx.open_or_create("f", CreateHow::Exclusive([v; 8]));
    let fh = by(1).await.unwrap();
    assert_eq!(by(1).await.unwrap(), fh);
    assert!(matches!(by(2).await, Err(GatewayError::AlreadyExists(_))));
}

/// `echo x >> f`: opening a file that exists opens it, and does not make an
/// empty one in its place. With size 0 (`echo x > f`) it is emptied, and
/// GUARDED refuses it.
#[tokio::test(flavor = "multi_thread")]
async fn creating_a_file_that_exists_opens_it() {
    let gw = gateway();
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let name = format!("f{i}");
        let fh = c.open(&name).await;
        c.store(&fh, 0, b"first").await;
        let fh = c.open(&name).await;
        c.store(&fh, 5, b"second").await;
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), b"firstsecond");
        assert_eq!(c.create(&name, Create::Guarded).await.0, EXIST);
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), b"firstsecond");
        let (status, fh) = c.create(&name, Create::Unchecked(Some(0))).await;
        assert_eq!(status, OK);
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), b"");
        c.store(&fh.unwrap(), 0, b"new").await;
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), b"new");
    }
}

/// SETATTR with a size cuts the file off or fills it with zeros. It is stored
/// when it is answered: no COMMIT follows it.
#[tokio::test(flavor = "multi_thread")]
async fn a_size_is_set_and_stored() {
    let gw = gateway();
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let name = format!("f{i}");
        let fh = c.open(&name).await;
        c.store(&fh, 0, b"12345678").await;
        for (size, want) in [
            (3, &b"123"[..]),
            (5, &b"123\0\0"[..]),
            (0, &b""[..]),
            (2, &b"\0\0"[..]),
        ] {
            assert_eq!(c.set_size(&fh, size).await, OK);
            assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), want);
        }
        // What was written and not yet committed is cut off too.
        assert_eq!(c.write(&fh, 0, b"abcdef").await.0, OK);
        assert_eq!(c.set_size(&fh, 4).await, OK);
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), b"abcd");
    }
}

/// WRITE says the data is not stored yet, and COMMIT stores it. The verifier
/// is the same in both, and another one after a restart, so that the client
/// writes again what a crash lost.
#[tokio::test(flavor = "multi_thread")]
async fn commit_stores_what_write_left_unstable() {
    let gw = gateway();
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let name = format!("f{i}");
        let fh = c.open(&name).await;
        let (status, tail) = c.write(&fh, 0, b"data").await;
        assert_eq!(status, OK);
        assert_eq!(tail[..4], [0; 4], "committed: UNSTABLE");
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), b"");
        let (status, verifier) = c.commit(&fh).await;
        assert_eq!(status, OK);
        assert_eq!(verifier, tail[4..], "one server, one verifier");
        assert_ne!(verifier, [0; 8]);
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), b"data");
        let after = node(&gw);
        let c = &Client::both(&after)[i];
        let fh = c.open(&name).await;
        assert_ne!(c.commit(&fh).await.1, verifier, "a new start");
    }
}

/// A client that asks for a stable write sends no COMMIT.
#[tokio::test(flavor = "multi_thread")]
async fn a_stable_write_is_stored_when_it_is_answered() {
    let gw = gateway();
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let name = format!("f{i}");
        let fh = c.open(&name).await;
        for (n, stable) in [(1, 1), (2, 2)] {
            let (status, tail) = c.write_as(&fh, n - 1, b"x", stable).await;
            assert_eq!(status, OK);
            assert_eq!(tail[..4], [0, 0, 0, 2], "committed: FILE_SYNC");
            let stored = c.elsewhere(&gw, &name).await.unwrap();
            assert_eq!(stored.len() as u64, n);
        }
    }
}

/// `fsync(2)`: what the client was told is stable is on disk, and a disk that
/// fails is reported.
#[tokio::test(flavor = "multi_thread")]
async fn commit_and_stable_writes_reach_the_disk() {
    let gw = gateway();
    let (syncs, broken) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let (count, fail) = (Arc::clone(&syncs), Arc::clone(&broken));
    gw.register_fsync_hook(Arc::new(move || {
        count.fetch_add(1, SeqCst);
        match fail.load(SeqCst) {
            0 => Ok(()),
            _ => Err(GatewayError::Upstream("disk".into())),
        }
    }));
    let ctx = node(&gw);
    for (i, c) in Client::both(&ctx).iter().enumerate() {
        let fh = c.open(&format!("f{i}")).await;
        syncs.store(0, SeqCst);
        c.write(&fh, 0, b"x").await;
        assert_eq!(syncs.load(SeqCst), 0, "unstable");
        assert_eq!(c.commit(&fh).await.0, OK);
        assert_eq!(syncs.load(SeqCst), 1, "COMMIT");
        c.write_as(&fh, 1, b"x", 2).await;
        assert_eq!(syncs.load(SeqCst), 2, "FILE_SYNC");
        assert_eq!(c.set_size(&fh, 1).await, OK);
        assert_eq!(syncs.load(SeqCst), 3, "SETATTR");
        broken.store(1, SeqCst);
        assert_ne!(c.commit(&fh).await.0, OK);
        assert_ne!(c.write_as(&fh, 1, b"x", 2).await.0, OK);
        broken.store(0, SeqCst);
        assert_eq!(c.commit(&fh).await.0, OK);
    }
}

/// A read is answered from the store, so what it shows is stored (I-V2).
#[tokio::test(flavor = "multi_thread")]
async fn a_read_shows_what_was_written_and_it_is_stored() {
    let gw = gateway();
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let name = format!("f{i}");
        let fh = c.open(&name).await;
        assert_eq!(c.ctx().read(&fh, 0, 9).await.unwrap().data, b"");
        assert_eq!(c.write(&fh, 0, b"data").await.0, OK);
        assert_eq!(c.ctx().read(&fh, 0, 9).await.unwrap().data, b"data");
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), b"data");
    }
}

/// One WRITE far out must not make the server reserve all that memory.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_past_the_largest_file_is_refused() {
    let gw = gateway();
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let name = format!("f{i}");
        let fh = c.open(&name).await;
        c.store(&fh, 0, b"data").await;
        for offset in [1 << 40, u64::MAX - 1] {
            assert_eq!(c.write(&fh, offset, b"far").await.0, FBIG);
        }
        assert_eq!(c.set_size(&fh, 1 << 40).await, FBIG);
        c.store(&fh, 4, b"!").await;
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), b"data!");
    }
}

/// A write through a handle of a file that is gone is refused. It used to
/// make a file that nobody can find.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_to_a_file_that_was_removed_is_refused() {
    let gw = gateway();
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let name = format!("f{i}");
        let fh = c.open(&name).await;
        c.store(&fh, 0, b"data").await;
        c.ctx().remove_file(&name).await.unwrap();
        assert_eq!(c.write(&fh, 0, b"late").await.0, STALE);
        assert_eq!(c.set_size(&fh, 0).await, STALE);
        assert_eq!(c.elsewhere(&gw, &name).await, None);
    }
}

/// The server keeps nothing of a file once it is stored.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_file_leaves_no_buffer() {
    let gw = gateway();
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let fh = c.open(&format!("f{i}")).await;
        c.store(&fh, 0, b"data").await;
        assert!(!c.ctx().holds_clear_text());
    }
}

/// A client takes a file whose `fileid` changes for another file (`ESTALE`),
/// and one whose change attribute stays for an unchanged one.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_file_is_the_same_file_and_has_changed() {
    let gw = gateway();
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let name = format!("f{i}");
        let fh = c.open(&name).await;
        let mut before = c.ctx().getattr(&fh).await.unwrap();
        for n in 0..3 {
            c.store(&fh, n, b"x").await;
            let now = c.ctx().getattr(&fh).await.unwrap();
            assert_eq!(now.fileid, before.fileid);
            assert_ne!(now.change, before.change);
            before = now;
        }
        let (found, attrs) = c.ctx().lookup_by_name(&name).await.unwrap().unwrap();
        let there = c.ctx().getattr(&found).await.unwrap();
        assert_eq!((attrs.fileid, attrs.change), (there.fileid, there.change));
        assert_eq!(there.change, before.change);
    }
}

/// What was answered with an error does not happen later.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_change_does_not_happen_later() {
    let (gw, full) = gateway_with_disk(false);
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let name = format!("f{i}");
        let fh = c.open(&name).await;
        c.store(&fh, 0, format!("{i}2345678").as_bytes()).await;
        full.store(true, SeqCst);
        assert_ne!(c.set_size(&fh, 3).await, OK);
        assert_ne!(c.write_as(&fh, 0, b"refused", 2).await.0, OK);
        full.store(false, SeqCst);
        let theirs = format!("theirs{i}").into_bytes();
        node(&gw).write_named(&name, theirs.clone()).await.unwrap();
        assert_eq!(c.commit(&fh).await.0, OK);
        let (now, _) = c.ctx().lookup_by_name(&name).await.unwrap().unwrap();
        assert_eq!(c.ctx().read(&now, 0, 9).await.unwrap().data, theirs);
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), theirs);
    }
}

/// A stable write or a new size that is refused takes along what others wrote
/// before it and did not commit yet. They are told, and write it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_change_tells_who_wrote_before_it() {
    let (gw, full) = gateway_with_disk(false);
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        for size in [true, false] {
            let name = format!("f{i}{size}");
            let fh = c.open(&name).await;
            let mine = format!("mine{i}{size}").into_bytes();
            let (_, told) = c.write(&fh, 0, &mine).await;
            full.store(true, SeqCst);
            if size {
                assert_ne!(c.set_size(&fh, 1).await, OK);
            } else {
                assert_ne!(c.write_as(&fh, 0, b"M", 2).await.0, OK);
            }
            full.store(false, SeqCst);
            let (status, verifier) = c.commit(&fh).await;
            assert_eq!(status, OK);
            assert_ne!(verifier, told[4..], "the client has to send it again");
            assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), b"");
            c.store(&fh, 0, &mine).await;
            assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), mine);
        }
    }
}

/// Data that too few nodes can take now is kept, and the client is asked to try
/// again.
#[tokio::test(flavor = "multi_thread")]
async fn writes_wait_for_nodes_that_are_away() {
    let nodes = Nodes::new(3, 2, EcStrategy::Replication { copies: 3 });
    let gw = gateway_over(nodes.store(0).0);
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let name = format!("f{i}");
        let fh = c.open(&name).await;
        let data = format!("data {i}").into_bytes();
        let (_, told) = c.write(&fh, 0, &data).await;
        nodes.only(&[0]);
        assert_eq!(c.commit(&fh).await.0, DELAY);
        // I-V2: nor does a reader get the file as it was before.
        let read = c.ctx().read(&fh, 0, 99).await.map(|read| read.data);
        let again = matches!(read, Err(GatewayError::ServiceUnavailable(_)));
        assert!(again, "{read:?}");
        nodes.all();
        let (status, verifier) = c.commit(&fh).await;
        assert_eq!((status, &verifier[..]), (OK, &told[4..]));
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), data);
    }
}

/// Data that cannot be stored is dropped. Every client that wrote some of it
/// sees another verifier and sends it again, and the file can still be read.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_sees_that_its_writes_were_dropped() {
    let (gw, full) = gateway_with_disk(false);
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        for stored in [true, false] {
            let name = format!("f{i}{stored}");
            let fh = c.open(&name).await;
            let before = if stored {
                name.clone().into_bytes()
            } else {
                Vec::new()
            };
            if stored {
                c.store(&fh, 0, &before).await;
            }
            let theirs = format!("theirs{i}{stored}").into_bytes();
            let (_, told) = c.write(&fh, 0, &theirs).await;
            full.store(true, SeqCst);
            assert_ne!(c.commit(&fh).await.0, OK, "the other client's commit");
            full.store(false, SeqCst);
            assert_eq!(c.ctx().read(&fh, 0, 99).await.unwrap().data, before);
            let (status, verifier) = c.commit(&fh).await;
            assert_eq!(status, OK);
            assert_ne!(verifier, told[4..], "the client has to send it again");
            c.store(&fh, 0, &theirs).await;
            assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), theirs);
        }
    }
}

/// A file that was removed before its writes were stored does not come back,
/// and the client is told that it is gone. The writes to one that was renamed
/// are stored under its new name.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_does_not_bring_back_a_file_that_is_gone() {
    let gw = gateway();
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        for here in [true, false] {
            for rename in [true, false] {
                let name = format!("f{i}{here}{rename}");
                let fh = c.open(&name).await;
                c.store(&fh, 0, name.as_bytes()).await;
                assert_eq!(c.write(&fh, 0, b"late").await.0, OK);
                let other = node(&gw);
                let by = if here { c.ctx() } else { &other };
                if rename {
                    by.rename_file(&name, &format!("{name}.new")).await.unwrap();
                } else {
                    by.remove_file(&name).await.unwrap();
                }
                let new = c.elsewhere(&gw, &format!("{name}.new")).await;
                assert_eq!(new.is_some(), rename);
                let status = if rename { OK } else { STALE };
                assert_eq!(c.commit(&fh).await.0, status, "{name}");
                assert_eq!(c.elsewhere(&gw, &name).await, None);
                if rename {
                    let stored = [b"late", &name.as_bytes()[4..]].concat();
                    let new = format!("{name}.new");
                    assert_eq!(c.elsewhere(&gw, &new).await.unwrap(), stored);
                    assert_eq!(c.ctx().read(&fh, 0, 99).await.unwrap().data, stored);
                }
            }
        }
    }
}

/// A file that was created here, stored elsewhere and removed there does not
/// come back.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_created_here_and_stored_elsewhere_stays_removed() {
    let gw = gateway();
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let name = format!("f{i}");
        let fh = c.open(&name).await;
        let other = node(&gw);
        other.write_named(&name, b"theirs".to_vec()).await.unwrap();
        assert_eq!(c.write(&fh, 6, b"+ours").await.0, OK);
        other.remove_file(&name).await.unwrap();
        assert_eq!(c.commit(&fh).await.0, STALE);
        assert_eq!(c.elsewhere(&gw, &name).await, None);

        // The same, when it was looked up here after the write.
        let name = format!("seen{i}");
        let fh = c.open(&name).await;
        assert_eq!(c.write(&fh, 0, b"ours").await.0, OK);
        other.write_named(&name, b"theirs".to_vec()).await.unwrap();
        c.ctx().lookup_by_name(&name).await.unwrap().unwrap();
        other.remove_file(&name).await.unwrap();
        assert_eq!(c.commit(&fh).await.0, STALE);
        assert_eq!(c.elsewhere(&gw, &name).await, None);
    }
}

/// A reader gets what is stored when what another client wrote cannot be.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_does_not_fail_for_what_another_client_wrote() {
    let (gw, full) = gateway_with_disk(false);
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        full.store(false, SeqCst);
        let fh = c.open(&format!("f{i}")).await;
        let empty = c.open(&format!("empty{i}")).await;
        let before = format!("before{i}").into_bytes();
        c.store(&fh, 0, &before).await;
        full.store(true, SeqCst);
        for (fh, stored) in [(fh, before), (empty, Vec::new())] {
            let late = format!("LATE{i}");
            let (status, verifier) = c.write(&fh, 0, late.as_bytes()).await;
            assert_eq!(status, OK);
            assert_eq!(c.ctx().read(&fh, 0, 99).await.unwrap().data, stored);
            // The writer is told.
            assert_ne!(c.commit(&fh).await, (OK, verifier[4..].to_vec()));
        }
    }
}

/// Once a LOOKUP has found what another node stored, a handle that was open
/// before reads that too.
#[tokio::test(flavor = "multi_thread")]
async fn an_open_handle_follows_what_another_node_stored() {
    let gw = gateway();
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let name = format!("f{i}");
        let fh = c.open(&name).await;
        c.store(&fh, 0, b"ours").await;
        let before = c.ctx().getattr(&fh).await.unwrap();
        let theirs = format!("theirs{i}").into_bytes();
        node(&gw).write_named(&name, theirs.clone()).await.unwrap();
        c.ctx().lookup_by_name(&name).await.unwrap().unwrap();
        assert_eq!(c.ctx().read(&fh, 0, 99).await.unwrap().data, theirs);
        let now = c.ctx().getattr(&fh).await.unwrap();
        assert_eq!((now.size, now.fileid), (7, before.fileid));
        assert_ne!(now.change, before.change);
    }
}

/// What is there and is no file is not opened as one.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_or_a_symlink_is_not_opened_as_a_file() {
    let ctx = node(&gateway());
    ctx.mkdir("dir").await.unwrap();
    ctx.symlink("link", "/there").await.unwrap();
    let [v3, v4] = Client::both(&ctx);
    for (name, status4) in [("dir", 21), ("link", 10029)] {
        for size in [None, Some(0)] {
            assert_eq!(v3.create(name, Create::Unchecked(size)).await.0, EXIST);
            assert_eq!(v4.create(name, Create::Unchecked(size)).await.0, status4);
        }
    }
}

/// Names in directories, over both protocol versions.
mod directories {
    use super::*;

    const NOENT: u32 = 2;
    const XDEV: u32 = 18;
    const NOTDIR: u32 = 20;
    const INVAL: u32 = 22;
    const NAMETOOLONG: u32 = 63;
    const NOTEMPTY: u32 = 66;
    const STALE: u32 = 70;

    impl Client<'_> {
        fn root(&self) -> Fh {
            self.ctx().handles.root_handle()
        }

        /// An op on `name` in `dir`; `then` is what follows the name.
        async fn named(
            &self,
            [v3, v4]: [u32; 2],
            dir: &Fh,
            name: &str,
            before: &[u32],
            then: &[u32],
        ) -> (u32, Vec<u8>) {
            let words = |w: &mut XdrWriter, words: &[u32]| {
                for word in words {
                    w.write_u32(*word);
                }
            };
            let reply = match self {
                Client::V3(ctx) => {
                    let body = args(|w| {
                        w.write_opaque(dir);
                        w.write_string(name);
                        words(w, then);
                    });
                    Self::v3(ctx, v3, body).await
                }
                Client::V4(ctx, s) => {
                    let op = args(|w| {
                        words(w, before);
                        w.write_string(name);
                        // createattrs: none
                        words(w, &then[..then.len().min(2)]);
                    });
                    let ops = [(22, args(|w| w.write_opaque(dir))), (v4, op), (10, vec![])];
                    Self::v4(ctx, s, &ops).await
                }
            };
            (XdrReader::new(&reply).read_u32().unwrap(), reply)
        }

        /// The handle in the reply to a CREATE, a MKDIR or a LOOKUP.
        fn handle(&self, reply: &[u8]) -> Fh {
            let at = match self {
                // LOOKUP has no "handle follows".
                Client::V3(_) if reply[4..8] == [0, 0, 0, 32] => 8,
                Client::V3(_) => 12,
                Client::V4(..) => reply.len() - 32,
            };
            reply[at..at + 32].try_into().unwrap()
        }

        async fn mkdir(&self, dir: &Fh, name: &str) -> Result<Fh, u32> {
            let (status, reply) = self.named([9, 6], dir, name, &[2], &[0; 6]).await;
            (status == OK).then(|| self.handle(&reply)).ok_or(status)
        }

        async fn lookup(&self, dir: &Fh, name: &str) -> Result<Fh, u32> {
            let (status, reply) = self.named([3, 15], dir, name, &[], &[]).await;
            (status == OK).then(|| self.handle(&reply)).ok_or(status)
        }

        /// Store a file.
        async fn file(&self, dir: &Fh, name: &str, data: &[u8]) -> Result<Fh, u32> {
            let (status, file) = self.create_in(dir, name, Create::Unchecked(None)).await;
            let file = file.ok_or(status)?;
            self.store(&file, 0, data).await;
            Ok(file)
        }

        async fn symlink(&self, dir: &Fh, name: &str, target: &str) -> u32 {
            match self {
                Client::V3(ctx) => {
                    let body = args(|w| {
                        w.write_opaque(dir);
                        w.write_string(name);
                        w.write_opaque_fixed(&[0; 24]); // attributes: none
                        w.write_string(target);
                    });
                    let reply = Self::v3(ctx, 10, body).await;
                    XdrReader::new(&reply).read_u32().unwrap()
                }
                Client::V4(ctx, s) => {
                    let op = args(|w| {
                        w.write_u32(5); // NF4LNK
                        w.write_string(target);
                        w.write_string(name);
                        w.write_opaque_fixed(&[0; 8]);
                    });
                    let reply = Self::on(ctx, s, dir, 6, op).await;
                    XdrReader::new(&reply).read_u32().unwrap()
                }
            }
        }

        async fn remove(&self, dir: &Fh, name: &str) -> u32 {
            self.gone([12, 28], dir, name).await
        }

        async fn rmdir(&self, dir: &Fh, name: &str) -> u32 {
            self.gone([13, 28], dir, name).await
        }

        async fn gone(&self, code: [u32; 2], dir: &Fh, name: &str) -> u32 {
            self.named(code, dir, name, &[], &[]).await.0
        }

        async fn rename(&self, from: (&Fh, &str), to: (&Fh, &str)) -> u32 {
            let reply = match self {
                Client::V3(ctx) => {
                    let body = args(|w| {
                        for (dir, name) in [from, to] {
                            w.write_opaque(dir);
                            w.write_string(name);
                        }
                    });
                    Self::v3(ctx, 14, body).await
                }
                Client::V4(ctx, s) => {
                    let put = |fh: &Fh| (22, args(|w| w.write_opaque(fh)));
                    let names = args(|w| {
                        w.write_string(from.1);
                        w.write_string(to.1);
                    });
                    let ops = [put(from.0), (32, vec![]), put(to.0), (29, names)];
                    Self::v4(ctx, s, &ops).await
                }
            };
            XdrReader::new(&reply).read_u32().unwrap()
        }

        /// What a file has, by its name; the status if it cannot be found.
        async fn at(&self, dir: &Fh, name: &str) -> Result<String, u32> {
            let file = self.lookup(dir, name).await?;
            let data = self.ctx().read(&file, 0, 64).await.unwrap().data;
            Ok(String::from_utf8(data).unwrap())
        }

        async fn list(&self, dir: &Fh) -> Vec<String> {
            let entries = self.ctx().readdir(dir).await.unwrap();
            let mut names: Vec<_> = entries.into_iter().map(|e| e.name).collect();
            names.sort();
            names
        }
    }

    /// `a/x`, `b/x` and `x` are three files, and each is where it was put.
    #[tokio::test(flavor = "multi_thread")]
    async fn files_of_one_name_in_two_directories_are_two_files() {
        for v in [0, 1] {
            let ctx = node(&gateway());
            let c = &Client::both(&ctx)[v];
            let root = c.root();
            let a = c.mkdir(&root, "a").await.unwrap();
            let b = c.mkdir(&root, "b").await.unwrap();
            let deep = c.mkdir(&a, "b").await.unwrap();
            let all = [(&root, "root"), (&a, "a"), (&b, "b"), (&deep, "a/b")];
            for (dir, data) in all {
                c.file(dir, "x", data.as_bytes()).await.unwrap();
            }
            for (dir, data) in all {
                assert_eq!(c.at(dir, "x").await.unwrap(), data);
            }
            // Version 4 opens what is there with OPEN, too.
            if let Client::V4(ctx, s) = c {
                for (dir, data) in all {
                    let open = args(|w| {
                        for word in [0, 1, 0, 0, 1] {
                            w.write_u32(word);
                        }
                        w.write_opaque(b"owner");
                        w.write_u32(0); // OPEN4_NOCREATE
                        w.write_u32(0); // CLAIM_NULL
                        w.write_string("x");
                    });
                    let dir = args(|w| w.write_opaque(dir));
                    let reply = Client::v4(ctx, s, &[(22, dir), (18, open), (10, vec![])]).await;
                    let file = c.handle(&reply);
                    assert_eq!(ctx.read(&file, 0, 64).await.unwrap().data, data.as_bytes());
                }
            }
            for dir in [&a, &b] {
                assert_eq!(c.symlink(dir, "link", "x").await, OK);
                assert_eq!(c.remove(dir, "link").await, OK);
            }
            assert_eq!(c.list(&root).await, ["a", "b", "x"]);
            assert_eq!(c.list(&a).await, ["b", "x"]);
            assert_eq!(c.list(&deep).await, ["x"]);

            assert_eq!(c.remove(&a, "x").await, OK);
            assert_eq!(c.at(&a, "x").await, Err(NOENT));
            assert_eq!(c.rename((&b, "x"), (&a, "y")).await, OK);
            assert_eq!(c.at(&a, "y").await.unwrap(), "b");
            assert_eq!(c.at(&b, "x").await, Err(NOENT));
            assert_eq!(c.at(&root, "x").await.unwrap(), "root");
            assert_eq!(c.at(&deep, "x").await.unwrap(), "a/b");
        }
    }

    /// A client lists the directory it asks for.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_client_lists_the_directory_it_names() {
        let ctx = node(&gateway());
        let clients = Client::both(&ctx);
        let root = clients[0].root();
        let dir = clients[0].mkdir(&root, "directory").await.unwrap();
        clients[0].file(&dir, "inside", b"data").await.unwrap();
        clients[0].file(&root, "outside", b"data").await.unwrap();
        let has =
            |reply: &[u8], name: &str| reply.windows(name.len()).any(|w| w == name.as_bytes());
        for (dir, inside) in [(&root, false), (&dir, true)] {
            // READDIR and READDIRPLUS, from the start.
            let v3 = |more: &'static [u32]| {
                args(|w| {
                    w.write_opaque(dir);
                    for word in more {
                        w.write_u32(*word);
                    }
                })
            };
            let v4 = args(|w| {
                for word in [0, 0, 0, 0, 4096, 4096, 0] {
                    w.write_u32(word);
                }
            });
            let Client::V4(ctx, session) = &clients[1] else {
                unreachable!()
            };
            let ops = [(22, args(|w| w.write_opaque(dir))), (26, v4)];
            let replies = [
                Client::v3(ctx, 16, v3(&[0, 0, 0, 0, 4096])).await,
                Client::v3(ctx, 17, v3(&[0, 0, 0, 0, 4096, 4096])).await,
                Client::v4(ctx, session, &ops).await,
            ];
            for (i, reply) in replies.iter().enumerate() {
                assert_eq!(has(reply, "inside"), inside, "{i}");
                assert_eq!(has(reply, "outside"), !inside, "{i}");
            }
        }
    }

    /// Whichever comes first, a file is never in a directory that is gone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_is_not_made_in_a_directory_that_goes() {
        let ctx = node(&gateway());
        let [v3, _] = Client::both(&ctx);
        let root = v3.root();
        let (mut made, mut gone) = (0, 0);
        for i in 0..200 {
            let name = format!("d{i}");
            let dir = v3.mkdir(&root, &name).await.unwrap();
            let (file, removed) = tokio::join!(
                async {
                    if i % 2 == 0 {
                        tokio::task::yield_now().await;
                    }
                    v3.file(&dir, "x", b"data").await
                },
                v3.rmdir(&root, &name),
            );
            match (file, removed) {
                (Ok(_), NOTEMPTY) => {
                    made += 1;
                    assert_eq!(v3.at(&dir, "x").await.unwrap(), "data");
                }
                (Err(STALE), OK) => gone += 1,
                (file, removed) => panic!("{} and {removed}", file.is_ok()),
            }
        }
        assert_eq!(made + gone, 200);
    }

    /// A name in the log is the whole path, as an S3 key is.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_in_a_directory_has_its_path_as_its_key() {
        let gw = gateway();
        let ctx = node(&gw);
        let [v3, _] = Client::both(&ctx);
        let dir = v3.mkdir(&v3.root(), "a").await.unwrap();
        v3.file(&dir, "x", b"data").await.unwrap();
        let named = gw
            .lookup_object_by_name(unidentified(TENANT), NS, "a/x")
            .await
            .unwrap();
        assert!(named.is_some());
    }

    /// Two servers, each with its own store, on one log.
    fn two_servers() -> [Arc<InMemoryGateway>; 2] {
        let log = Arc::new(MemShardStore::new());
        log.create_shard(SHARD, TENANT, NodeId(1), ShardConfig::default());
        let chunks: Arc<dyn AsyncChunkOps> = kiseki_chunk::arc_async(ChunkStore::new());
        [0, 1].map(|_| gateway_on(&log, Arc::clone(&chunks)))
    }

    /// GH #556: an `NFSv4` client keeps a listing for as long as the directory's
    /// change attribute stays what it was. The names may come from another node.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_directory_says_that_it_may_have_changed() {
        let [here, there] = two_servers().map(|gw| node(&gw));
        let (here, there) = (&Client::both(&here)[1], &Client::both(&there)[1]);
        let root = here.root();
        let dir = here.mkdir(&root, "d").await.unwrap();
        for dir in [root, dir] {
            let before = here.ctx().getattr(&dir).await.unwrap();
            there.file(&dir, "x", b"data").await.unwrap();
            let now = here.ctx().getattr(&dir).await.unwrap();
            assert!(now.change > before.change);
            assert_eq!(now.fileid, before.fileid);
        }
    }

    /// I-V2: directories and symlinks are in the log. Another node has them,
    /// and a handle from one server means the same on another, as it does
    /// after a restart.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_one_node_makes_every_node_has() {
        for v in [0, 1] {
            let [here, there] = two_servers().map(|gw| node(&gw));
            let (here, there) = (&Client::both(&here)[v], &Client::both(&there)[v]);
            let root = here.root();
            let dir = here.mkdir(&root, "d").await.unwrap();
            assert_eq!(here.symlink(&dir, "link", "../f").await, OK);
            here.file(&dir, "x", b"data").await.unwrap();

            assert_eq!(there.lookup(&root, "d").await, Ok(dir));
            assert_eq!(there.at(&dir, "x").await.unwrap(), "data");
            assert_eq!(there.list(&root).await, ["d"]);
            assert_eq!(there.list(&dir).await, ["link", "x"]);
            let link = there.lookup(&dir, "link").await.unwrap();
            assert_eq!(there.ctx().readlink(&link).await.unwrap(), "../f");
            assert_eq!(here.ctx().readlink(&link).await.unwrap(), "../f");
            let attrs = there.ctx().getattr(&link).await.unwrap();
            assert_eq!((attrs.file_type, attrs.size), (FileType::Symlink, 4));

            // Changes there are changes here.
            assert_eq!(there.mkdir(&root, "d").await, Err(EXIST));
            assert_eq!(there.rmdir(&root, "d").await, NOTEMPTY);
            assert_eq!(there.rename((&dir, "link"), (&root, "link")).await, OK);
            assert_eq!(here.lookup(&root, "link").await, Ok(link));
            assert_eq!(here.list(&dir).await, ["x"]);
            assert_eq!(there.remove(&dir, "x").await, OK);
            assert_eq!(there.rename((&root, "d"), (&root, "e")).await, OK);
            assert_eq!(here.file(&dir, "y", b"").await.map(|_| ()), Ok(()));
            here.file(&dir, "z", b"in e").await.unwrap();
            let e = there.lookup(&root, "e").await.unwrap();
            assert_eq!((e, there.at(&e, "z").await.unwrap()), (dir, "in e".into()));
            assert_eq!(there.remove(&root, "link").await, OK);
            assert_eq!(here.lookup(&root, "link").await, Err(NOENT));
            assert!(here.ctx().readlink(&link).await.is_err());
            let empty = here.mkdir(&root, "empty").await.unwrap();
            assert_eq!(there.rmdir(&root, "empty").await, OK);
            assert_eq!(here.file(&empty, "x", b"").await, Err(STALE));
        }
    }

    /// I-V2: so is a file that nothing was written to yet.
    #[tokio::test(flavor = "multi_thread")]
    async fn whatever_was_created_is_there_on_every_node() {
        for v in [0, 1] {
            let [here, there] = two_servers().map(|gw| node(&gw));
            let (here, there) = (&Client::both(&here)[v], &Client::both(&there)[v]);
            let root = here.root();
            let dir = here.mkdir(&root, "d").await.unwrap();
            let make = |name: &'static str| here.create_in(&dir, name, Create::Guarded);
            let x = make("x").await.1.unwrap();
            assert_eq!(there.lookup(&dir, "x").await, Ok(x));
            assert_eq!(there.list(&dir).await, ["x"]);
            assert_eq!(there.at(&dir, "x").await.unwrap(), "");
            assert_eq!(there.rmdir(&root, "d").await, NOTEMPTY);
            let taken = there.create_in(&dir, "x", Create::Guarded).await;
            assert_eq!(taken.0, EXIST);

            // Its handle is good on every node.
            assert_eq!(there.rename((&dir, "x"), (&root, "y")).await, OK);
            here.ctx().posix_read_floor().await.unwrap();
            assert_eq!(here.ctx().getattr(&x).await.unwrap().size, 0);
            there.store(&x, 0, b"theirs").await;
            assert_eq!(here.at(&root, "y").await.unwrap(), "theirs");
            here.store(&x, 6, b" and ours").await;
            assert_eq!(there.at(&root, "y").await.unwrap(), "theirs and ours");
            assert_eq!(here.list(&dir).await, [""; 0]);

            // One that nobody has used there before.
            let z = make("z").await.1.unwrap();
            there.store(&z, 0, b"data").await;
            assert_eq!(here.at(&dir, "z").await.unwrap(), "data");
            // Its object is another one now, and it is the same file.
            let w = make("w").await.1.unwrap();
            there.ctx().posix_read_floor().await.unwrap();
            let before = there.ctx().getattr(&w).await.unwrap();
            // Times are in milliseconds.
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            here.store(&w, 0, b"data").await;
            there.ctx().posix_read_floor().await.unwrap();
            let now = there.ctx().getattr(&w).await.unwrap();
            assert_eq!((before.size, now.size), (0, 4));
            assert_eq!(before.fileid, now.fileid);
            assert_ne!(before.change, now.change);
            // A client takes what it has cached for old when the time is
            // another one, and every node says the same.
            assert!(before.modified < now.modified);
            let same = here.ctx().getattr(&w).await.unwrap();
            assert_eq!(same.modified, now.modified);

            assert_eq!(there.remove(&dir, "w").await, OK);
            assert_eq!(there.remove(&dir, "z").await, OK);
            assert_eq!(here.rmdir(&root, "d").await, OK);
        }
    }

    /// The verifier of an exclusive create is in the log: its client can
    /// repeat it on another node, and after the file was written to.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_exclusive_create_is_repeated_on_another_node() {
        let [here, there] = two_servers().map(|gw| node(&gw));
        let by = |v| CreateHow::Exclusive([v; 8]);
        let fh = here.open_or_create("f", by(1)).await.unwrap();
        there.posix_read_floor().await.unwrap();
        assert_eq!(there.open_or_create("f", by(1)).await.unwrap(), fh);
        Client::V3(&here).store(&fh, 0, b"data").await;
        there.posix_read_floor().await.unwrap();
        assert!(there.open_or_create("f", by(1)).await.is_ok());
        let other = there.open_or_create("f", by(2)).await;
        assert!(matches!(other, Err(GatewayError::AlreadyExists(_))));
    }

    /// A client of another node finds a new file and writes to it before its
    /// creator has the answer. The file is the creator's all the same.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_file_that_another_node_wrote_to_was_created_here() {
        let log = Arc::new(MemShardStore::new());
        log.create_shard(SHARD, TENANT, NodeId(1), ShardConfig::default());
        let chunks: Arc<dyn AsyncChunkOps> = kiseki_chunk::arc_async(ChunkStore::new());
        let there = node(&gateway_on(&log, Arc::clone(&chunks)));
        // Up to date, but it does not see its own change yet.
        let slow = gateway_behind(&log, chunks);
        let creating = {
            let here = node(&slow);
            tokio::spawn(async move {
                let fh = here.open_or_create("f", CreateHow::Guarded).await?;
                here.read(&fh, 0, 99).await.map(|r| r.data)
            })
        };
        let fh = loop {
            there.posix_read_floor().await.unwrap();
            if let Some((fh, _)) = there.lookup_by_name("f").await.unwrap() {
                break fh;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        Client::V3(&there).store(&fh, 0, b"theirs").await;
        follow(&slow, &log);
        assert_eq!(creating.await.unwrap().unwrap(), b"theirs");
    }

    /// Two nodes store the same file at the same time. Both succeed, the file
    /// is what one of them wrote, and no name is lost.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_nodes_store_one_file() {
        let [here, there] = two_servers().map(|gw| Arc::new(node(&gw)));
        for i in 0..20 {
            let name = format!("f{i}");
            let fh = here.open_or_create(&*name, CreateHow::Guarded).await;
            let fh = fh.unwrap();
            there.posix_read_floor().await.unwrap();
            there.lookup_by_name(&name).await.unwrap().unwrap();
            let store = |ctx: &Arc<Ctx>, data: &'static [u8]| {
                let ctx = Arc::clone(ctx);
                tokio::spawn(async move { Client::V3(&ctx).store(&fh, 0, data).await })
            };
            let (a, b) = tokio::join!(store(&here, b"one"), store(&there, b"two"));
            a.unwrap();
            b.unwrap();
            for ctx in [&here, &there] {
                ctx.posix_read_floor().await.unwrap();
                let (at, _) = ctx.lookup_by_name(&name).await.unwrap().unwrap();
                let data = ctx.read(&at, 0, 99).await.unwrap().data;
                assert!(data == b"one" || data == b"two", "{data:?}");
            }
        }
    }

    /// @lemma I-V2, I-V3. Each node starts from the same file and changes
    /// another part of it. Both changes are acknowledged, so both are there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_nodes_change_parts_of_one_file() {
        let [here, there] = two_servers().map(|gw| node(&gw));
        let content = async |ctx: &Ctx, fh: &Fh| {
            ctx.posix_read_floor().await.unwrap();
            ctx.read(fh, 0, 99).await.unwrap().data
        };
        for (i, (mine, theirs)) in Client::both(&here)
            .iter()
            .zip(&Client::both(&there))
            .enumerate()
        {
            let fh = mine.open(&format!("f{i}")).await;
            mine.store(&fh, 0, b"0123456789").await;
            assert_eq!(content(&there, &fh).await, b"0123456789");
            // Unstable, so each server has the file as it was.
            assert_eq!(mine.write(&fh, 0, b"A").await.0, OK);
            assert_eq!(theirs.write(&fh, 9, b"B+").await.0, OK);
            assert_eq!(theirs.commit(&fh).await.0, OK);
            assert_eq!(mine.commit(&fh).await.0, OK);
            assert_eq!(content(&here, &fh).await, b"A12345678B+");
            assert_eq!(content(&there, &fh).await, b"A12345678B+");
            // A size is a change too, and what was written before it goes.
            assert_eq!(mine.write(&fh, 6, b"gone").await.0, OK);
            assert_eq!(mine.write(&fh, 1, b"C").await.0, OK);
            theirs.store(&fh, 2, b"D").await;
            // Without this, the server drops it: its client may be gone.
            assert_eq!(mine.commit(&fh).await.0, OK);
            theirs.store(&fh, 7, b"E").await;
            assert_eq!(mine.set_size(&fh, 5).await, OK);
            assert_eq!(content(&there, &fh).await, b"ACD34");
        }
    }

    /// @lemma I-V2, I-V3. A client goes on writing while the server makes the
    /// changes again in what another node stored.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_write_while_the_changes_are_made_again_is_kept() {
        let log = Arc::new(MemShardStore::new());
        log.create_shard(SHARD, TENANT, NodeId(1), ShardConfig::default());
        let inner: Arc<dyn AsyncChunkOps> = kiseki_chunk::arc_async(ChunkStore::new());
        let slow = Arc::new(Chunks {
            inner: Arc::clone(&inner),
            slow: true,
            full: Arc::default(),
        });
        let here = Arc::new(node(&gateway_on(&log, slow)));
        let there = node(&gateway_on(&log, inner));
        let fh = Client::V3(&here).open("f").await;
        Client::V3(&here).store(&fh, 0, b"0123456789").await;
        assert_eq!(Client::V3(&here).write(&fh, 0, b"A").await.0, OK);
        there.posix_read_floor().await.unwrap();
        Client::V3(&there).store(&fh, 9, b"B").await;
        let commit = {
            let here = Arc::clone(&here);
            tokio::spawn(async move { Client::V3(&here).commit(&fh).await.0 })
        };
        // The file is being read again, which takes 100 ms.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(Client::V3(&here).write(&fh, 5, b"C").await.0, OK);
        assert_eq!(commit.await.unwrap(), OK);
        assert_eq!(Client::V3(&here).commit(&fh).await.0, OK);
        there.posix_read_floor().await.unwrap();
        assert_eq!(there.read(&fh, 0, 99).await.unwrap().data, b"A1234C678B");
    }

    /// The same with many at once: nobody's acknowledged byte is lost.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_nodes_append_to_one_file_side_by_side() {
        let [here, there] = two_servers().map(|gw| Arc::new(node(&gw)));
        let fh = Client::V3(&here).open("f").await;
        let put = |ctx: &Arc<Ctx>, first: u64| {
            let ctx = Arc::clone(ctx);
            tokio::spawn(async move {
                for at in (first..40).step_by(2) {
                    let (status, _) = Client::V3(&ctx).write_as(&fh, at, b"x", 2).await;
                    assert_eq!(status, OK, "{at}");
                }
            })
        };
        let (a, b) = tokio::join!(put(&here, 0), put(&there, 1));
        a.unwrap();
        b.unwrap();
        here.posix_read_floor().await.unwrap();
        assert_eq!(here.read(&fh, 0, 99).await.unwrap().data, [b'x'; 40]);
    }

    /// Of all who make one name at the same moment one succeeds, whatever node
    /// they ask: the order of the log decides.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_of_two_nodes_makes_a_name() {
        let [here, there] = two_servers().map(|gw| Arc::new(node(&gw)));
        for i in 0..40 {
            let (name, file) = (format!("d{i}"), i % 2 == 0);
            let ask = |ctx: &Arc<Ctx>| {
                let (ctx, name) = (Arc::clone(ctx), name.clone());
                tokio::spawn(async move {
                    if file {
                        return ctx.open_or_create(&*name, CreateHow::Guarded).await;
                    }
                    ctx.mkdir(&*name).await.map(|(fh, _)| fh)
                })
            };
            let (a, b) = tokio::join!(ask(&here), ask(&there));
            let (a, b) = (a.unwrap(), b.unwrap());
            let (made, refused) = if a.is_ok() { (a, b) } else { (b, a) };
            assert!(matches!(refused, Err(GatewayError::AlreadyExists(_))));
            for ctx in [&here, &there] {
                ctx.posix_read_floor().await.unwrap();
                let (fh, _) = ctx.lookup_by_name(&name).await.unwrap().unwrap();
                assert_eq!(fh, *made.as_ref().unwrap());
            }
        }
    }

    /// What one node found out about a name is old when its change gets into
    /// the log: the log judges again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_name_that_changed_meanwhile_is_not_touched() {
        let [here, there] = two_servers();
        let (a, b) = (node(&here), node(&there));
        a.write_named("f", b"data".to_vec()).await.unwrap();
        let (d, _) = b.mkdir("d").await.unwrap();
        let id =
            |fh: &Fh| kiseki_common::ids::CompositionId(uuid::Uuid::from_slice(&fh[..16]).unwrap());

        // The gateway is asked past the check that NFS makes first.
        let f = here
            .lookup_object_by_name(unidentified(TENANT), NS, "f")
            .await;
        let f = f.unwrap().unwrap();
        let change = |file, name: &str, to: Option<&str>| {
            let change = NamedChange {
                id: uuid::Uuid::new_v4(),
                namespace_id: NS,
                file,
                name: name.into(),
                to: to.map(str::to_owned),
            };
            let here = &here;
            async move {
                here.change_name(unidentified(TENANT), change, &Sends::default())
                    .await
            }
        };
        for (what, from, to) in [(f, "f", "d"), (id(&d), "d", "f")] {
            let refused = change(what, from, Some(to)).await;
            assert!(
                matches!(refused, Err(GatewayError::AlreadyExists(_))),
                "{refused:?}"
            );
        }
        b.rename_file("d", "e").await.unwrap();
        let refused = change(id(&d), "d", None).await;
        assert!(
            matches!(refused, Err(GatewayError::NotFound(_))),
            "{refused:?}"
        );
        for ctx in [&a, &b] {
            ctx.posix_read_floor().await.unwrap();
            assert_eq!(ctx.lookup_by_name("e").await.unwrap().unwrap().0, d);
            assert!(ctx.lookup_by_name("f").await.unwrap().is_some());
        }
        change(id(&d), "e", None).await.unwrap();
        assert!(a.lookup_by_name("e").await.unwrap().is_none());

        // "f" is "g" by now, and must not be called done.
        b.rename_file("f", "g").await.unwrap();
        b.mkdir("h").await.unwrap();
        let refused = change(f, "f", Some("h")).await;
        assert!(
            matches!(refused, Err(GatewayError::NotFound(_))),
            "{refused:?}"
        );
    }

    /// An object does not bury a directory that another node made, and takes
    /// the name of one that another node removed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_object_and_a_directory_of_another_node() {
        let [here, there] = two_servers();
        let (a, b) = (node(&here), node(&there));
        a.mkdir("first").await.unwrap();
        b.posix_read_floor().await.unwrap();
        let complete = |name: String| {
            let there = Arc::clone(&there);
            async move {
                let upload = there
                    .start_multipart(unidentified(TENANT), NS, &name)
                    .await
                    .unwrap();
                there.upload_part(&upload, 1, b"data").await.unwrap();
                there.complete_multipart(&upload, Some(&name)).await
            }
        };
        // Over S3: a write that goes straight into the log meets the barrier
        // whether there are directories or not.
        let object = |name: String| {
            let there = Arc::clone(&there);
            async move {
                let put = WriteRequest {
                    name: Some(name),
                    ..WriteRequest::new(Requester::unidentified(TENANT), NS, b"data".to_vec())
                };
                there.write(put).await.map(|_| ())
            }
        };
        for i in 0..20 {
            let (put, multi) = (format!("p{i}"), format!("m{i}"));
            a.mkdir(&*put).await.unwrap();
            let refused = object(put.clone()).await;
            assert!(matches!(refused, Err(GatewayError::AlreadyExists(_))));
            let refused = b.write_named(&put, b"data".to_vec()).await.map(|_| ());
            assert!(matches!(refused, Err(GatewayError::AlreadyExists(_))));
            a.rmdir(&*put).await.unwrap();
            object(put).await.unwrap();
            a.mkdir(&*multi).await.unwrap();
            let refused = complete(multi.clone()).await;
            assert!(matches!(refused, Err(GatewayError::AlreadyExists(_))));
            a.rmdir(&*multi).await.unwrap();
            complete(multi).await.unwrap();
        }
    }

    /// A handle that a client made up from a file's is not a directory's.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_handle_is_only_what_its_row_is() {
        let ctx = node(&gateway());
        let [v3, _] = Client::both(&ctx);
        let root = v3.root();
        v3.file(&root, "f", b"data").await.unwrap();
        let dir = v3.mkdir(&root, "d").await.unwrap();
        let (file, _) = ctx.lookup_by_name("f").await.unwrap().unwrap();
        let mark = |fh: &Fh, mark| {
            let mut fh = *fh;
            fh[16] = mark;
            fh
        };
        for made_up in [mark(&file, dir[16]), mark(&dir, 0xFC), mark(&file, 0xFC)] {
            assert!(ctx.getattr(&made_up).await.is_err());
            assert!(ctx.readlink(&made_up).await.is_err());
            assert!(ctx.readdir(&made_up).await.is_err());
        }
        assert!(ctx.read(&mark(&dir, 0), 0, 4).await.is_err());
    }

    /// S3 has objects only: what NFS made besides them is not there, and an
    /// object does not take a directory's name.
    #[tokio::test(flavor = "multi_thread")]
    async fn objects_are_files_only() {
        let gw = gateway();
        let ctx = node(&gw);
        ctx.mkdir("d").await.unwrap();
        ctx.symlink("l", "d").await.unwrap();
        ctx.write_named("f", b"data".to_vec()).await.unwrap();
        ctx.posix_read_floor().await.unwrap();
        let listed = gw.list_named(unidentified(TENANT), NS, None).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(gw.list(unidentified(TENANT), NS).await.unwrap().len(), 1);
        for name in ["d", "l"] {
            let surface = ReadSurface::PosixFloorMet;
            let (who, name_of) = (unidentified(TENANT), FileRef::Name(name));
            let there = gw.file_now(who, NS, name_of, surface, Tells::Nothing);
            let id = there.await.unwrap().unwrap().file;
            let named = gw
                .lookup_object_by_name(unidentified(TENANT), NS, name)
                .await;
            assert_eq!(named.unwrap(), None);
            let gone = gw.attributes(unidentified(TENANT), NS, id).await;
            assert!(matches!(gone, Err(GatewayError::NotFound(_))));
            assert!(!gw
                .delete_by_name(unidentified(TENANT), NS, name)
                .await
                .unwrap());
            let deleted = gw.delete(unidentified(TENANT), NS, id).await;
            assert!(matches!(deleted, Err(GatewayError::NotFound(_))));
            let read = gw.read(ReadRequest {
                who: Requester::unidentified(TENANT),
                namespace_id: NS,
                composition_id: id,
                offset: 0,
                length: 1,
                surface: ReadSurface::default(),
            });
            assert!(matches!(read.await, Err(GatewayError::NotFound(_))));
            assert!(ctx.lookup_by_name(name).await.unwrap().is_some());
        }
        let refused = ctx.write_named("d", b"data".to_vec()).await;
        assert!(matches!(refused, Err(GatewayError::AlreadyExists(_))));
        let upload = gw
            .start_multipart(unidentified(TENANT), NS, "d")
            .await
            .unwrap();
        gw.upload_part(&upload, 1, b"data").await.unwrap();
        let refused = gw.complete_multipart(&upload, Some("d")).await;
        assert!(
            matches!(refused, Err(GatewayError::AlreadyExists(_))),
            "{refused:?}"
        );
        assert!(ctx.lookup_by_name("d").await.unwrap().is_some());
    }

    /// Nothing is removed, replaced or moved along with a directory unseen.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_directory_with_something_in_it_stays() {
        for v in [0, 1] {
            let ctx = node(&gateway());
            let c = &Client::both(&ctx)[v];
            let root = c.root();
            let full = c.mkdir(&root, "full").await.unwrap();
            c.file(&full, "x", b"data").await.unwrap();
            let empty = c.mkdir(&root, "empty").await.unwrap();
            c.file(&root, "file", b"file").await.unwrap();

            assert_eq!(c.rmdir(&root, "full").await, NOTEMPTY);
            assert_eq!(c.remove(&root, "full").await, NOTEMPTY);
            // `mv` copies on this one.
            assert_eq!(c.rename((&root, "full"), (&root, "new")).await, XDEV);
            assert_eq!(c.rename((&root, "empty"), (&root, "full")).await, NOTEMPTY);
            assert_eq!(c.rename((&root, "empty"), (&empty, "in")).await, INVAL);
            for name in ["full", "file"] {
                assert_eq!(c.mkdir(&root, name).await, Err(EXIST));
            }
            assert_eq!(c.rmdir(&root, "nothing").await, NOENT);
            if v == 0 {
                assert_eq!(c.rmdir(&root, "file").await, NOTDIR);
            }
            assert_eq!(c.at(&full, "x").await.unwrap(), "data");
            assert_eq!(c.at(&root, "file").await.unwrap(), "file");

            // Without data in it, too: such a file is in this node's index.
            let made = c.named([8, 6], &empty, "new", &[1], &[0; 7]).await.0;
            assert_eq!((made, c.rmdir(&root, "empty").await), (OK, NOTEMPTY));
            assert_eq!(c.remove(&empty, "new").await, OK);
            assert_eq!(c.rmdir(&root, "empty").await, OK);
        }
    }

    /// A handle leads to its directory, under whatever name it has now.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_directory_handle_follows_its_directory() {
        for v in [0, 1] {
            let ctx = node(&gateway());
            let c = &Client::both(&ctx)[v];
            let root = c.root();
            let dir = c.mkdir(&root, "old").await.unwrap();
            assert_eq!(c.rename((&root, "old"), (&root, "new")).await, OK);
            let other = c.mkdir(&root, "old").await.unwrap();
            assert_ne!(dir, other);
            c.file(&dir, "x", b"moved").await.unwrap();
            assert_eq!(c.list(&other).await, [""; 0]);
            let new = c.lookup(&root, "new").await.unwrap();
            assert_eq!(c.at(&new, "x").await.unwrap(), "moved");

            assert_eq!(c.rmdir(&root, "old").await, OK);
            assert_eq!(c.file(&other, "x", b"").await, Err(STALE));
            assert_eq!(c.mkdir(&other, "d").await, Err(STALE));
            assert_eq!(c.lookup(&other, "x").await, Err(STALE));
            assert!(ctx.getattr(&other).await.is_err());
            if let Client::V4(ctx, s) = c {
                // As chmod: no size, stateid and attributes all zero.
                let mode = args(|w| w.write_opaque_fixed(&[0; 24]));
                let reply = Client::on(ctx, s, &other, 34, mode).await;
                assert_eq!(XdrReader::new(&reply).read_u32().unwrap(), STALE);
            }
        }
    }

    /// What cannot be a name, and what is no directory.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_name_is_one_component_in_a_directory() {
        for v in [0, 1] {
            let ctx = node(&gateway());
            let c = &Client::both(&ctx)[v];
            let root = c.root();
            for name in ["", ".", "..", "a/b"] {
                assert_eq!(c.mkdir(&root, name).await, Err(INVAL), "{name:?}");
            }
            let long = "n".repeat(256);
            assert_eq!(c.mkdir(&root, &long).await, Err(NAMETOOLONG));
            let target = "t".repeat(4097);
            assert_eq!(c.symlink(&root, "l", &target).await, NAMETOOLONG);
            assert_eq!(c.symlink(&root, "l", &target[1..]).await, OK);
            c.mkdir(&root, &long[1..]).await.unwrap();
            let file = c.file(&root, "file", b"data").await.unwrap();
            assert_eq!(c.file(&file, "x", b"").await, Err(NOTDIR));
            // Clients that never look `default` up name files from here.
            let pseudo = ctx.handles.pseudo_root_handle();
            assert_eq!(c.at(&pseudo, "file").await.unwrap(), "data");
        }
    }

    /// An S3 key can have parts that are no names. A client would refuse the
    /// whole listing for one of them.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listing_has_only_what_can_be_opened() {
        let gw = gateway();
        let ctx = node(&gw);
        for key in ["ok", "a/b", "/x", "..", "dir/"] {
            ctx.write_named(key, b"data".to_vec()).await.unwrap();
        }
        let [v3, _] = Client::both(&ctx);
        assert_eq!(v3.list(&v3.root()).await, ["ok"]);
        let there = node(&gw);
        let [v3, _] = Client::both(&there);
        assert_eq!(v3.list(&v3.root()).await, ["ok"]);
    }

    /// What was just moved into a directory keeps it, also while this node's
    /// store has not applied the rename.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_directory_stays_for_a_file_that_was_just_moved_in() {
        let ctx = node(&gateway());
        ctx.mkdir("d").await.unwrap();
        ctx.write_named("x", b"data".to_vec()).await.unwrap();
        ctx.posix_read_floor().await.unwrap();
        ctx.rename_file("x", "d/x").await.unwrap();
        let refused = ctx.rename_file("d", "e").await;
        assert!(matches!(refused, Err(GatewayError::CrossShardRename)));
        ctx.rename_file("d/x", "d/y").await.unwrap();
        let refused = ctx.rmdir("d").await;
        assert!(matches!(refused, Err(GatewayError::DirectoryNotEmpty)));
    }

    /// OPEN of the current handle cannot create: it gives no name.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_without_a_name_is_not_created() {
        let ctx = node(&gateway());
        let [c, v4] = Client::both(&ctx);
        let Client::V4(_, session) = &v4 else {
            unreachable!()
        };
        let open = args(|w| {
            for word in [0, 3, 0, 0, 1] {
                w.write_u32(word);
            }
            w.write_opaque(b"owner");
            w.write_opaque_fixed(&[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            w.write_u32(4); // CLAIM_FH
        });
        let reply = Client::on(&ctx, session, &c.root(), 18, open).await;
        assert_eq!(XdrReader::new(&reply).read_u32().unwrap(), INVAL);
        assert_eq!(c.list(&c.root()).await, [""; 0]);
    }
}

/// Two servers. What one of them stored, renamed or removed counts for a write
/// through the other, whose own store has not followed yet.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_is_behind_catches_up_before_it_writes() {
    let log = Arc::new(MemShardStore::new());
    log.create_shard(SHARD, TENANT, NodeId(1), ShardConfig::default());
    let chunks = kiseki_chunk::arc_async(ChunkStore::new());
    let here = gateway_on(&log, Arc::clone(&chunks));
    let there = gateway_on(&log, chunks);
    let other = node(&there);
    for (i, c) in Client::both(&node(&here)).iter().enumerate() {
        // Created here, and stored there.
        let name = format!("created{i}");
        let fh = c.open(&name).await;
        other.write_named(&name, b"theirs".to_vec()).await.unwrap();
        c.ctx().buffer_write(&fh, 6, b"+ours").await.unwrap();
        assert_eq!(c.commit(&fh).await.0, OK);
        assert_eq!(c.elsewhere(&there, &name).await.unwrap(), b"theirs+ours");

        // Stored here, and removed there before the commit.
        let name = format!("removed{i}");
        let fh = c.open(&name).await;
        c.store(&fh, 0, b"data").await;
        c.ctx().buffer_write(&fh, 0, b"late").await.unwrap();
        other.posix_read_floor().await.unwrap(); // as a REMOVE request does
        other.remove_file(&name).await.unwrap();
        let refused = c.ctx().flush_writes(&fh).await;
        assert!(matches!(refused, Err(GatewayError::NotFound(_))));
        assert_eq!(c.elsewhere(&there, &name).await, None);
    }
}

/// Chunks whose reads another server's writes get in between, or which cannot
/// be read, and whose writes stop at a gate.
struct Contested {
    inner: Arc<dyn AsyncChunkOps>,
    /// Who writes a byte at 9 during each read, and how long that takes.
    meanwhile: std::sync::Mutex<Option<(Arc<Ctx>, Fh, Duration)>>,
    broken: AtomicBool,
    reads: AtomicU32,
    shut: AtomicBool,
    arrived: tokio::sync::Semaphore,
    open: tokio::sync::Semaphore,
}

#[async_trait::async_trait]
impl AsyncChunkOps for Contested {
    async fn read_chunk(&self, id: &ChunkId, len: Option<u64>) -> Result<Envelope, ChunkError> {
        if self.broken.load(SeqCst) {
            return Err(ChunkError::Io("broken".into()));
        }
        let chunk = self.inner.read_chunk(id, len).await;
        let meanwhile = self.meanwhile.lock().unwrap().clone();
        if let Some((there, fh, time)) = meanwhile {
            let n = self.reads.fetch_add(1, SeqCst);
            let byte = [b'a' + u8::try_from(n % 26).unwrap()];
            let wrote = Client::V3(&there).write_as(&fh, 9, &byte, 2).await;
            assert_eq!(wrote.0, OK);
            tokio::time::sleep(time).await;
        }
        chunk
    }
    async fn write_chunk(&self, envelope: Envelope, pool: &str) -> Result<bool, ChunkError> {
        if self.shut.load(SeqCst) {
            self.arrived.add_permits(1);
            self.open.acquire().await.unwrap().forget();
        }
        self.inner.write_chunk(envelope, pool).await
    }
    async fn increment_refcount(&self, id: &ChunkId) -> Result<u64, ChunkError> {
        self.inner.increment_refcount(id).await
    }
    async fn try_increment_if_exists(&self, id: &ChunkId) -> Result<Option<u64>, ChunkError> {
        self.inner.try_increment_if_exists(id).await
    }
    async fn decrement_refcount(&self, id: &ChunkId) -> Result<u64, ChunkError> {
        self.inner.decrement_refcount(id).await
    }
    async fn set_retention_hold(&self, id: &ChunkId, name: &str) -> Result<(), ChunkError> {
        self.inner.set_retention_hold(id, name).await
    }
    async fn release_retention_hold(&self, id: &ChunkId, name: &str) -> Result<(), ChunkError> {
        self.inner.release_retention_hold(id, name).await
    }
    async fn gc(&self) -> u64 {
        self.inner.gc().await
    }
    async fn refcount(&self, id: &ChunkId) -> Result<u64, ChunkError> {
        self.inner.refcount(id).await
    }
}

/// Two servers with a file of ten bytes that both have. The hydrator of the
/// first one can be halted, and its chunks are [`Contested`].
struct TwoServers {
    here: Arc<Ctx>,
    there: Arc<Ctx>,
    stores: [Arc<InMemoryGateway>; 2],
    chunks: Arc<Contested>,
    halted: Arc<AtomicBool>,
    fh: Fh,
}

impl TwoServers {
    async fn new() -> Self {
        let log = Arc::new(MemShardStore::new());
        log.create_shard(SHARD, TENANT, NodeId(1), ShardConfig::default());
        let inner: Arc<dyn AsyncChunkOps> = kiseki_chunk::arc_async(ChunkStore::new());
        let chunks = Arc::new(Contested {
            inner: Arc::clone(&inner),
            meanwhile: std::sync::Mutex::default(),
            broken: AtomicBool::default(),
            reads: AtomicU32::default(),
            shut: AtomicBool::default(),
            arrived: tokio::sync::Semaphore::new(0),
            open: tokio::sync::Semaphore::new(0),
        });
        let first = gateway_behind(&log, Arc::clone(&chunks) as _);
        let halted = Arc::new(AtomicBool::new(false));
        tokio::spawn(follow_until(
            Arc::clone(&first),
            Arc::clone(&log),
            Arc::clone(&halted),
        ));
        let second = gateway_on(&log, inner);
        let (here, there) = (Arc::new(node(&first)), Arc::new(node(&second)));
        let fh = Client::V3(&here).open("f").await;
        Client::V3(&here).store(&fh, 0, b"0123456789").await;
        there.posix_read_floor().await.unwrap();
        Self {
            here,
            there,
            stores: [first, second],
            chunks,
            halted,
            fh,
        }
    }

    /// The first server gets all of its store from the second one, and never
    /// judges the entries that this leads past.
    fn install_base(&self) {
        self.install_base_without(&[]);
    }

    /// The same, from a server that has removed these rows.
    fn install_base_without(&self, gone: &[kiseki_common::ids::CompositionId]) {
        let [to, from] = self.stores.each_ref().map(|s| s.compositions_handle());
        let base = from.with_storage_locked(|s| s.export_shard_base(SHARD));
        let mut base = base.unwrap();
        base.compositions.retain(|row| !gone.contains(&row.id));
        let at = base.last_applied;
        to.with_storage_locked(|s| s.install_shard_base(base, &[]))
            .unwrap();
        to.base_installed(SHARD);
        to.set_applied(SHARD, at);
        to.hydration().notify_applied();
    }

    async fn content(&self) -> Vec<u8> {
        self.there.posix_read_floor().await.unwrap();
        self.there.read(&self.fh, 0, 99).await.unwrap().data
    }
}

/// [`follow`], but not while `halted`.
async fn follow_until(gw: Arc<InMemoryGateway>, log: Arc<MemShardStore>, halted: Arc<AtomicBool>) {
    let store = gw.compositions_handle();
    let follower = || {
        let follower = CompositionHydrator::new(Arc::clone(&store), SHARD);
        follower.with_name_keys(hydrate::tenant_keys())
    };
    let mut now = follower();
    loop {
        if halted.load(SeqCst) {
            now = follower();
        } else if now.poll(log.as_ref()).await > 0 {
            store.hydration().notify_applied();
            continue;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// @lemma I-V2. A node that passed a refused flush with a base, and so did not
/// judge it, makes the change again. The file is not gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_write_that_a_base_led_past_is_made_again() {
    for stable in [true, false] {
        let two = TwoServers::new().await;
        two.chunks.shut.store(true, SeqCst);
        let (here, fh) = (Arc::clone(&two.here), two.fh);
        let write = tokio::spawn(async move {
            let c = Client::V3(&here);
            if stable {
                return c.write_as(&fh, 0, b"A", 2).await.0;
            }
            assert_eq!(c.write(&fh, 0, b"A").await.0, OK);
            c.commit(&fh).await.0
        });
        two.chunks.arrived.acquire().await.unwrap().forget();
        // It is made from the file as it was, and is not in the log yet.
        two.halted.store(true, SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        Client::V3(&two.there).store(&fh, 9, b"B").await;
        two.chunks.shut.store(false, SeqCst);
        two.chunks.open.add_permits(1);
        // Now it gets there, and only the other server judges it.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!write.is_finished());
        assert_eq!(two.content().await, b"012345678B");
        two.install_base();
        two.halted.store(false, SeqCst);
        assert_eq!(write.await.unwrap(), OK, "stable: {stable}");
        assert_eq!(two.content().await, b"A12345678B");
    }
}

/// @lemma I-L16 (ADR-040 D12). A flush was made, and others stored the file after it. A node
/// that hears of neither, and gets a base without the rows that were replaced, does not make
/// the change again: over theirs, it would undo it. Nor does it have the client do so: if it
/// was stored for somebody else, a COMMIT says what came of it, under the same verifier.
#[tokio::test(flavor = "multi_thread")]
async fn a_flush_that_was_made_and_replaced_is_not_made_again() {
    const IO: u32 = 5;
    for (both_are_gone, by) in [true, false]
        .into_iter()
        .flat_map(|gone| ["a stable write", "a commit", "a reader"].map(|by| (gone, by)))
    {
        let case = format!("both gone: {both_are_gone}, by {by}");
        let two = TwoServers::new().await;
        two.chunks.shut.store(true, SeqCst);
        let (here, fh) = (Arc::clone(&two.here), two.fh);
        let write = tokio::spawn(async move {
            let c = Client::V3(&here);
            if by == "a stable write" {
                return c.write_as(&fh, 0, b"A", 2).await.0;
            }
            let (status, told) = c.write(&fh, 0, b"A").await;
            assert_eq!(status, OK);
            if by == "a commit" {
                return c.commit(&fh).await.0;
            }
            assert_eq!(here.read(&fh, 0, 9).await.unwrap().data[0], b'B');
            let (status, verifier) = c.commit(&fh).await;
            if status != OK {
                // Another client can have written some of it, too.
                assert_eq!(c.commit(&fh).await.0, status);
                assert_eq!(c.write(&fh, 9, b"9").await.1[4..], told[4..]);
                return status;
            }
            assert_eq!(verifier, told[4..]);
            status
        });
        two.chunks.arrived.acquire().await.unwrap().forget();
        two.halted.store(true, SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        two.chunks.shut.store(false, SeqCst);
        two.chunks.open.add_permits(1);
        // It gets there, and only the other server judges it.
        while two.content().await != b"A123456789" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!write.is_finished(), "{case}");
        Client::V3(&two.there).store(&two.fh, 0, b"B").await;
        let store = two.stores[1].compositions_handle();
        let over = store.with_storage_locked(|s| s.replaced(None, 9)).unwrap();
        let heir = |id: &kiseki_common::ids::CompositionId| {
            let row = store.with_storage_locked(|s| s.get(*id)).unwrap();
            row.unwrap().node.replaced_by.unwrap()
        };
        let made: Vec<_> = (over.iter().map(heir))
            .filter(|heir| over.contains(heir))
            .collect();
        assert_eq!((over.len(), made.len()), (2, 1), "{case}");
        two.install_base_without(if both_are_gone { &over } else { &made });
        two.halted.store(false, SeqCst);
        // With what it was made from, the row says what came of it.
        let answer = if both_are_gone { IO } else { OK };
        assert_eq!(write.await.unwrap(), answer, "{case}");
        assert_eq!(two.content().await, b"B123456789", "{case}");
    }
}

/// A file that changes each time a flush has read it: the client is told to
/// ask again after a while, and its data is still there.
async fn a_contested_flush(each: Duration, within: Duration) {
    let two = TwoServers::new().await;
    let c = Client::V3(&two.here);
    assert_eq!(c.write(&two.fh, 0, b"A").await.0, OK);
    Client::V3(&two.there).store(&two.fh, 9, b"B").await;
    let there = (Arc::clone(&two.there), two.fh, each);
    *two.chunks.meanwhile.lock().unwrap() = Some(there);
    let began = std::time::Instant::now();
    assert_eq!(c.commit(&two.fh).await.0, DELAY);
    assert!(began.elapsed() < within, "{:?}", began.elapsed());

    *two.chunks.meanwhile.lock().unwrap() = None;
    let theirs = two.content().await[9];
    assert_eq!(c.commit(&two.fh).await.0, OK);
    let both = [b"A12345678".as_slice(), &[theirs]].concat();
    assert_eq!(two.content().await, both);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_flush_that_is_refused_all_the_time_keeps_its_data() {
    a_contested_flush(Duration::ZERO, Duration::from_secs(60)).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "slow: waits until a flush gives up, 5 s"]
async fn a_flush_does_not_hold_a_file_for_long() {
    a_contested_flush(Duration::from_secs(1), Duration::from_secs(9)).await;
}

/// The changes are to be made again and the file cannot be read right now.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_that_fails_while_changes_are_made_again_drops_nothing() {
    let two = TwoServers::new().await;
    let c = Client::V3(&two.here);
    assert_eq!(c.write(&two.fh, 0, b"A").await.0, OK);
    Client::V3(&two.there).store(&two.fh, 9, b"B").await;
    two.chunks.broken.store(true, SeqCst);
    assert_eq!(c.commit(&two.fh).await.0, DELAY);
    two.chunks.broken.store(false, SeqCst);
    assert_eq!(c.commit(&two.fh).await.0, OK);
    assert_eq!(two.content().await, b"A12345678B");
}
