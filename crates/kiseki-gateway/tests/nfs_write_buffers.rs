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

use kiseki_chunk::store::ChunkStore;
use kiseki_chunk::{AsyncChunkOps, ChunkError};
use kiseki_chunk_cluster::ec::EcStrategy;
use kiseki_common::ids::{ChunkId, NamespaceId, NodeId, OrgId, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::HydratorRegistry;
use kiseki_crypto::envelope::Envelope;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs3_server::handle_nfs3_first_message;
use kiseki_gateway::nfs4_server::{handle_nfs4_first_compound, SessionManager};
use kiseki_gateway::nfs_ops::{CreateHow, NfsContext};
use kiseki_gateway::nfs_xdr::{RpcCallHeader, XdrReader, XdrWriter};
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::LogOps;
use kiseki_log::MemShardStore;
use nodes::Nodes;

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
    HydratorRegistry::new(gw.compositions_handle(), Arc::clone(log) as _, None)
        .with_name_keys(hydrate::tenant_keys())
        .register(SHARD);
    Arc::new(gw)
}

fn node(gw: &Arc<InMemoryGateway>) -> Ctx {
    NfsContext::new(NfsGateway::new(Arc::clone(gw)), TENANT, NS)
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
    V4(&'a Ctx, SessionManager),
}

/// How a file is opened for writing.
#[derive(Clone, Copy)]
enum Create {
    Unchecked(Option<u64>),
    Guarded,
}

impl Client<'_> {
    fn both(ctx: &Ctx) -> [Client<'_>; 2] {
        [Client::V3(ctx), Client::V4(ctx, SessionManager::new())]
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
        let (header, bytes) = call(4, 1, &body);
        handle_nfs4_first_compound(&header, &bytes, ctx, s).await[24..].to_vec()
    }

    async fn on(ctx: &Ctx, s: &SessionManager, fh: &Fh, code: u32, op: Vec<u8>) -> Vec<u8> {
        Self::v4(ctx, s, &[(22, args(|w| w.write_opaque(fh))), (code, op)]).await
    }

    /// Open `name` and create it if need be. The status, and the handle.
    async fn create(&self, name: &str, how: Create) -> (u32, Option<Fh>) {
        match self {
            Client::V3(ctx) => {
                let root = ctx.handles.root_handle(NS, TENANT);
                let body = args(|w| {
                    w.write_opaque(&root);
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
                let ops = [(24, Vec::new()), (18, open), (10, Vec::new())];
                let reply = Self::v4(ctx, s, &ops).await;
                let status = u32::from_be_bytes(reply[..4].try_into().unwrap());
                if status == OK {
                    // After the COMPOUND header and PUTROOTFH: OPEN and its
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
        (status, reply[reply.len() - tail..].to_vec())
    }

    /// Write and COMMIT.
    async fn store(&self, fh: &Fh, offset: u64, data: &[u8]) {
        assert_eq!(self.write(fh, offset, data).await.0, OK);
        assert_eq!(self.commit(fh).await.0, OK);
    }

    /// What another node reads under `name`.
    async fn elsewhere(&self, gw: &Arc<InMemoryGateway>, name: &str) -> Option<Vec<u8>> {
        let other = node(gw);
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

/// Two handles of one file: neither write is lost, in either order.
#[tokio::test(flavor = "multi_thread")]
async fn two_handles_of_a_file_write_into_one_buffer() {
    let gw = gateway();
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let name = format!("f{i}");
        let fh = c.open(&name).await;
        c.store(&fh, 0, b"........").await;
        let (found, _) = c.ctx().lookup_by_name(&name).await.unwrap().unwrap();
        assert_ne!(found, fh);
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
        assert_eq!(c.elsewhere(&gw, &name).await, None);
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
        assert!(c.ctx().write_buffers.lock().unwrap().is_empty());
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

/// A stable write or a new size that is refused leaves what others wrote
/// before it and did not commit yet.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_change_leaves_the_writes_before_it() {
    let (gw, full) = gateway_with_disk(false);
    for (i, c) in Client::both(&node(&gw)).iter().enumerate() {
        let name = format!("f{i}");
        let fh = c.open(&name).await;
        let mine = format!("mine{i}").into_bytes();
        let (_, told) = c.write(&fh, 0, &mine).await;
        full.store(true, SeqCst);
        assert_ne!(c.set_size(&fh, 1).await, OK);
        assert_ne!(c.write_as(&fh, 0, b"M", 2).await.0, OK);
        full.store(false, SeqCst);
        assert_eq!(c.commit(&fh).await, (OK, told[4..].to_vec()));
        assert_eq!(c.elsewhere(&gw, &name).await.unwrap(), mine);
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

/// A file that was removed or renamed before its writes were stored does not
/// come back. The client is told that it is gone.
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
                    if here {
                        continue; // it takes the writes along
                    }
                    by.rename_file(&name, &format!("{name}.new")).await.unwrap();
                } else {
                    by.remove_file(&name).await.unwrap();
                }
                assert_eq!(c.commit(&fh).await.0, STALE, "{name}");
                assert_eq!(c.elsewhere(&gw, &name).await, None);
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
