//! A client that reads through a pNFS layout sees what was written past it.
//! Every request goes over the wire format.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

#[path = "common/hydrate.rs"]
#[allow(dead_code)]
mod hydrate;

#[path = "common/who.rs"]
mod who;
use kiseki_common::rights::Requester;
use who::unidentified;

use kiseki_chunk::store::ChunkStore;
use kiseki_chunk::AsyncChunkOps;
use kiseki_common::ids::{CompositionId, NamespaceId, NodeId, OrgId, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::HydratorRegistry;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs4_server::{handle_nfs4_first_compound, SessionManager};
use kiseki_gateway::nfs_ops::NfsContext;
use kiseki_gateway::nfs_xdr::{RpcCallHeader, XdrReader, XdrWriter};
use kiseki_gateway::ops::{GatewayOps, ReadSurface, WriteRequest, WriteSurface};
use kiseki_gateway::pnfs::{MdsLayoutConfig, MdsLayoutManager, PnfsFhMacKey};
use kiseki_gateway::pnfs_ds_server::{default_now_ms, dispatch_ds_compound, DsContext};
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::LogOps;
use kiseki_log::MemShardStore;

type Fh = [u8; 32];

const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(1));
const SHARD: ShardId = ShardId(uuid::Uuid::from_u128(1));
const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));
const OTHER_TENANT: OrgId = OrgId(uuid::Uuid::from_u128(8));
const OTHER_NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(2));
/// The tenant's own too, and not the one that the server serves.
const SECOND_NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(3));

const OK: u32 = 0;
const STALE: u32 = 70;
const NOTSUPP: u32 = 10004;
const UNAVAILABLE: u32 = 10059;

const READ: u32 = 1;
const READ_WRITE: u32 = 2;

/// One server: the metadata server and the data server on it.
struct Node {
    gw: Arc<InMemoryGateway>,
    mds: NfsContext<Arc<InMemoryGateway>>,
    ds: DsContext<InMemoryGateway>,
}

/// Servers that share a log and their chunks. Each has its own store.
fn nodes<const N: usize>() -> [Node; N] {
    let log = Arc::new(MemShardStore::new());
    log.create_shard(SHARD, TENANT, NodeId(1), ShardConfig::default());
    let chunks = kiseki_chunk::arc_async(ChunkStore::new());
    std::array::from_fn(|_| node(&log, Arc::clone(&chunks)))
}

fn node(log: &Arc<MemShardStore>, chunks: Arc<dyn AsyncChunkOps>) -> Node {
    let store = CompositionStore::new().with_log(Arc::clone(log) as Arc<dyn LogOps + Send + Sync>);
    for (id, tenant_id) in [(NS, TENANT), (OTHER_NS, OTHER_TENANT), (SECOND_NS, TENANT)] {
        store.add_namespace(kiseki_composition::namespace::Namespace {
            id,
            tenant_id,
            shard_id: SHARD,
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),
            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });
    }
    let key = SystemMasterKey::new([0; 32], KeyEpoch(1));
    let gw = InMemoryGateway::new(store, chunks, key).with_tenant_keys(hydrate::tenant_keys());
    HydratorRegistry::new(gw.compositions_handle(), Arc::clone(log) as _, None)
        .with_name_keys(hydrate::tenant_keys())
        .register(SHARD);
    let gw = Arc::new(gw);

    let mac_key = PnfsFhMacKey::from_bytes([0xab; 32]);
    let config = MdsLayoutConfig {
        storage_ds_addrs: vec!["10.0.0.1:2052".into(), "10.0.0.2:2052".into()],
        ..MdsLayoutConfig::default()
    };
    let layouts = Arc::new(MdsLayoutManager::new(mac_key.clone(), config));
    let mds = NfsContext::with_storage_nodes_and_mgr(
        NfsGateway::new(Arc::clone(&gw)),
        Requester::unidentified(TENANT),
        NS,
        vec![],
        Some(Arc::clone(&layouts)),
    );
    let ds = DsContext {
        tenant_id: TENANT,
        gateway: Arc::clone(&gw),
        mac_key,
        stripe_size_bytes: 1_048_576,
        rt: tokio::runtime::Handle::current(),
        now_ms: Arc::new(default_now_ms),
        mds_layout_manager: Some(layouts),
        recording: None,
    };
    Node { gw, mds, ds }
}

fn args(write: impl FnOnce(&mut XdrWriter)) -> Vec<u8> {
    let mut w = XdrWriter::new();
    write(&mut w);
    w.into_bytes()
}

/// `PUTFH`, and one more operation on the file.
fn compound(fh: &[u8], code: u32, op: &[u8]) -> Vec<u8> {
    let mut body = args(|w| {
        w.write_opaque(&[]); // tag
        w.write_u32(1); // minor version
        w.write_u32(2);
        w.write_u32(22);
        w.write_opaque(fh);
        w.write_u32(code);
    });
    body.extend_from_slice(op);
    body
}

fn header() -> Vec<u8> {
    args(|w| {
        for word in [7, 0, 2, 100_003, 4, 1, 0, 0, 0, 0] {
            w.write_u32(word);
        }
    })
}

/// The status of the second operation, and what comes after it.
fn second(reply: &[u8]) -> (u32, Vec<u8>) {
    let mut r = XdrReader::new(&reply[24..]);
    let _status = r.read_u32().unwrap();
    r.read_opaque().unwrap(); // tag
    assert_eq!(r.read_u32().unwrap(), 2, "PUTFH was refused");
    assert_eq!((r.read_u32().unwrap(), r.read_u32().unwrap()), (22, OK));
    r.read_u32().unwrap(); // operation
    let status = r.read_u32().unwrap();
    let rest = r.read_opaque_fixed(r.remaining()).unwrap();
    (status, rest)
}

impl Node {
    async fn open(&self, name: &str, data: &[u8]) -> Fh {
        let fh = self
            .mds
            .open_or_create(name, kiseki_gateway::nfs_ops::CreateHow::Guarded)
            .await
            .unwrap();
        self.write(&fh, data).await;
        fh
    }

    /// WRITE to the metadata server at the start of the file, and COMMIT.
    async fn write(&self, fh: &Fh, data: &[u8]) {
        self.mds.buffer_write(fh, 0, data).await.unwrap();
        self.mds.commit_writes(fh).await.unwrap();
    }

    /// LAYOUTGET. The handle that each mirror of the layout has.
    async fn layout(&self, fh: &Fh, mode: u32) -> Result<Vec<Vec<u8>>, u32> {
        let op = args(|w| {
            w.write_bool(false);
            w.write_u32(4); // flexible files
            w.write_u32(mode);
            w.write_u64(0);
            w.write_u64(u64::MAX);
            w.write_u64(0);
            w.write_opaque_fixed(&[0; 16]);
            w.write_u32(65_536);
        });
        let (status, rest) = self.metadata_server(fh, 50, &op).await;
        if status != OK {
            return Err(status);
        }
        let mut r = XdrReader::new(&rest);
        r.read_bool().unwrap(); // return on close
        r.read_opaque_fixed(16).unwrap();
        assert_eq!(r.read_u32().unwrap(), 1, "one segment");
        r.read_u64().unwrap();
        r.read_u64().unwrap();
        assert_eq!(r.read_u32().unwrap(), mode);
        r.read_u32().unwrap();
        let body = r.read_opaque().unwrap();
        let mut r = XdrReader::new(&body);
        r.read_u64().unwrap(); // stripe unit
        let mirrors = r.read_u32().unwrap();
        Ok((0..mirrors)
            .map(|_| {
                assert_eq!(r.read_u32().unwrap(), 1);
                r.read_opaque_fixed(16).unwrap(); // device
                r.read_u32().unwrap(); // efficiency
                r.read_opaque_fixed(16).unwrap(); // stateid
                assert_eq!(r.read_u32().unwrap(), 1);
                let fh = r.read_opaque().unwrap();
                r.read_opaque().unwrap(); // user
                r.read_opaque().unwrap(); // group
                fh
            })
            .collect())
    }

    /// One operation on the metadata server of this node.
    async fn metadata_server(&self, fh: &[u8], code: u32, op: &[u8]) -> (u32, Vec<u8>) {
        let mut bytes = header();
        let call = RpcCallHeader::decode(&mut XdrReader::new(&bytes)).unwrap();
        bytes.extend(compound(fh, code, op));
        let sessions = SessionManager::new();
        second(&handle_nfs4_first_compound(&call, &bytes, &self.mds, &sessions).await)
    }

    /// What a client that has the file open sees of it here: its size and
    /// its bytes, or the status of GETATTR and of READ.
    async fn open_file(&self, fh: &Fh) -> (Result<u64, u32>, Result<Vec<u8>, u32>) {
        let size = args(|w| {
            w.write_u32(1);
            w.write_u32(1 << 4);
        });
        let (status, attrs) = self.metadata_server(fh, 9, &size).await;
        let size = attrs.last_chunk::<8>().map(|b| u64::from_be_bytes(*b));
        let read = args(|w| {
            w.write_opaque_fixed(&[0; 16]);
            w.write_u64(0);
            w.write_u32(4096);
        });
        let (read, rest) = self.metadata_server(fh, 25, &read).await;
        let data = || {
            let mut r = XdrReader::new(&rest);
            r.read_bool().unwrap(); // end of file
            r.read_opaque().unwrap()
        };
        let size = (status == OK).then(|| size.unwrap()).ok_or(status);
        (size, (read == OK).then(data).ok_or(read))
    }

    /// One operation on the data server of this node.
    async fn data_server(&self, fh: &[u8], code: u32, op: &[u8]) -> (u32, Vec<u8>) {
        let call = RpcCallHeader::decode(&mut XdrReader::new(&header())).unwrap();
        let body = compound(fh, code, op);
        let mut reader = XdrReader::new(&body);
        let sessions = SessionManager::new();
        let nobody = Requester::unidentified(TENANT);
        second(&dispatch_ds_compound(&call, &mut reader, &self.ds, &sessions, &nobody).await)
    }

    async fn read(&self, fh: &[u8]) -> Result<Vec<u8>, u32> {
        let op = args(|w| {
            w.write_opaque_fixed(&[0; 16]);
            w.write_u64(0);
            w.write_u32(4096);
        });
        let (status, rest) = self.data_server(fh, 25, &op).await;
        if status != OK {
            return Err(status);
        }
        let mut r = XdrReader::new(&rest);
        r.read_bool().unwrap(); // end of file
        Ok(r.read_opaque().unwrap())
    }
}

/// A client sends a write to every mirror, so each data server would store
/// the file (ADR-038 rev 4).
#[tokio::test(flavor = "multi_thread")]
async fn a_client_gets_no_layout_to_write_with() {
    let [a] = nodes();
    let fh = a.open("f", b"data").await;
    assert_eq!(a.layout(&fh, READ_WRITE).await, Err(UNAVAILABLE));
    assert_eq!(a.layout(&fh, READ).await.unwrap().len(), 2);
    // Not even one that was given out for reading.
    assert_eq!(a.layout(&fh, READ_WRITE).await, Err(UNAVAILABLE));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_data_server_takes_no_writes() {
    let [a] = nodes();
    let fh = a.open("f", b"data").await;
    let there = &a.layout(&fh, READ).await.unwrap()[0];
    let write = args(|w| {
        w.write_opaque_fixed(&[0; 16]);
        w.write_u64(0);
        w.write_u32(0);
        w.write_opaque(b"more");
    });
    assert_eq!(a.data_server(there, 38, &write).await.0, NOTSUPP);
    let commit = args(|w| {
        w.write_u64(0);
        w.write_u32(0);
    });
    assert_eq!(a.data_server(there, 5, &commit).await.0, NOTSUPP);
    assert_eq!(a.read(there).await.unwrap(), b"data");
}

/// The client that wrote through the metadata server reads its own write, and
/// so does every other, whichever mirror it reads from.
#[tokio::test(flavor = "multi_thread")]
async fn a_layout_does_not_answer_with_what_was_there_before() {
    let [a, b] = nodes();
    let fh = a.open("f", b"old").await;
    let before = a.layout(&fh, READ).await.unwrap();
    for (node, there) in [&a, &b].into_iter().zip(&before) {
        assert_eq!(node.read(there).await.unwrap(), b"old");
    }
    a.write(&fh, b"new").await;
    for (node, there) in [&a, &b].into_iter().zip(&before) {
        assert_eq!(node.read(there).await, Err(STALE));
    }
    // The client asks again with the handle it has open.
    let after = a.layout(&fh, READ).await.unwrap();
    for (node, there) in [&a, &b].into_iter().zip(&after) {
        assert_eq!(node.read(there).await.unwrap(), b"new");
    }
}

/// Another protocol on another node writes the file or takes it away.
#[tokio::test(flavor = "multi_thread")]
async fn a_layout_ends_with_its_file() {
    let [a, b] = nodes();
    let replaced = a.open("replaced", b"old").await;
    let removed = a.open("removed", b"old").await;
    let renamed = a.open("renamed", b"old").await;
    let mut layouts = Vec::new();
    for fh in [&replaced, &removed, &renamed] {
        layouts.push(a.layout(fh, READ).await.unwrap().remove(0));
    }
    b.gw.write(put(NS, TENANT, Some("replaced"))).await.unwrap();
    b.gw.delete_by_name(unidentified(TENANT), NS, "removed")
        .await
        .unwrap();
    b.mds.rename_file("renamed", "elsewhere").await.unwrap();
    assert_eq!(a.read(&layouts[0]).await, Err(STALE));
    assert_eq!(a.read(&layouts[1]).await, Err(STALE));
    assert_eq!(a.read(&layouts[2]).await.unwrap(), b"old");

    // The client goes back to the metadata server with the handle it has open.
    assert_eq!(a.mds.getattr(&replaced).await.unwrap().size, 6);
    assert_eq!(a.mds.read(&replaced, 0, 99).await.unwrap().data, b"theirs");
    let after = &a.layout(&replaced, READ).await.unwrap()[0];
    assert_eq!(a.read(after).await.unwrap(), b"theirs");
    assert_eq!(a.mds.read(&renamed, 0, 99).await.unwrap().data, b"old");

    // No name leads to this one, so nobody could tell when it is replaced.
    let id = nameless(&b.gw).await;
    assert_eq!(a.layout(&handle(id), READ).await, Err(UNAVAILABLE));
}

/// A client keeps a file open, and another node changes it. The handle leads
/// to the file and not to an object it once had.
#[tokio::test(flavor = "multi_thread")]
async fn an_open_file_is_the_one_that_is_there_now() {
    let [a, b] = nodes();
    let gone = (Err(STALE), Err(STALE));
    let theirs = (Ok(6), Ok(b"theirs".to_vec()));
    let old = (Ok(3), Ok(b"old".to_vec()));
    let replace = |name| b.gw.write(put(NS, TENANT, Some(name)));

    let removed = a.open("removed", b"old").await;
    b.gw.delete_by_name(unidentified(TENANT), NS, "removed")
        .await
        .unwrap();
    assert_eq!(a.open_file(&removed).await, gone);

    let replaced = a.open("replaced", b"old").await;
    replace("replaced").await.unwrap();
    b.gw.delete_by_name(unidentified(TENANT), NS, "replaced")
        .await
        .unwrap();
    assert_eq!(a.open_file(&replaced).await, gone);

    // Another file takes the name it had.
    let renamed = a.open("log", b"old").await;
    b.gw.posix_read_floor(NS).await.unwrap(); // as a request does first
    b.mds.rename_file("log", "log.1").await.unwrap();
    assert_eq!(a.open_file(&renamed).await, old);
    replace("log").await.unwrap();
    assert_eq!(a.open_file(&renamed).await, old);
    replace("log.1").await.unwrap();
    b.gw.delete_by_name(unidentified(TENANT), NS, "log")
        .await
        .unwrap();
    assert_eq!(a.open_file(&renamed).await, theirs);

    // Created here, and written elsewhere only.
    let created = a
        .mds
        .open_or_create("created", kiseki_gateway::nfs_ops::CreateHow::Guarded)
        .await
        .unwrap();
    assert_eq!(a.open_file(&created).await, (Ok(0), Ok(vec![])));
    replace("created").await.unwrap();
    assert_eq!(a.open_file(&created).await, theirs);
}

/// A client can make a file's handle of a directory's or a symlink's.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_file_has_a_layout() {
    let [a] = nodes();
    let (dir, _) = a.mds.mkdir("d").await.unwrap();
    let (link, _) = a.mds.symlink("l", "target").await.unwrap();
    for mut fh in [dir, link] {
        fh[16] = 0;
        assert_eq!(a.layout(&fh, READ).await, Err(UNAVAILABLE));
    }
}

/// The first write to an empty file replaces its object, and there is nothing
/// to read before.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_file_has_no_layout() {
    let [a, b] = nodes();
    let fh = a.open("f", b"").await;
    for node in [&a, &b] {
        node.gw.posix_read_floor(NS).await.unwrap();
        assert_eq!(node.layout(&fh, READ).await, Err(UNAVAILABLE));
    }
}

/// Anybody can make a handle up out of an id. One of a file that is another
/// tenant's, or in another namespace, gets what one of no file gets.
#[tokio::test(flavor = "multi_thread")]
async fn a_made_up_handle_does_not_tell_of_a_file_elsewhere() {
    let [a] = nodes();
    let mut ids = vec![CompositionId(uuid::Uuid::from_u128(99))];
    for (ns, tenant) in [(OTHER_NS, OTHER_TENANT), (SECOND_NS, TENANT)] {
        let theirs = a.gw.write(put(ns, tenant, Some("f"))).await;
        ids.push(theirs.unwrap().composition_id);
    }
    for id in ids {
        let fh = handle(id);
        assert_eq!(a.layout(&fh, READ).await, Err(UNAVAILABLE));
        let read = a.mds.read(&fh, 0, 9).await;
        assert!(matches!(read, Err(GatewayError::NotFound(_))), "{read:?}");
        a.mds.buffer_write(&fh, 0, b"x").await.unwrap_err();
        let name =
            a.gw.current_name(unidentified(TENANT), NS, id, ReadSurface::Posix);
        assert_eq!(name.await.unwrap(), None);
    }
}

/// @lemma I-Acc3. Nothing over NFS leads to an object that has no name: not a
/// handle that is made of its id, nor its id as a name, nor a listing.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_without_a_name_is_not_there() {
    let [a] = nodes();
    let id = nameless(&a.gw).await;
    let mut fh = handle(id);
    for mark in 0..=u8::MAX {
        fh[16] = mark;
        assert_eq!(a.layout(&fh, READ).await, Err(UNAVAILABLE));
        a.mds.read(&fh, 0, 9).await.unwrap_err();
        a.mds.buffer_write(&fh, 0, b"x").await.unwrap_err();
    }
    let name = id.0.to_string();
    assert!(a.mds.lookup_by_name(&name).await.unwrap().is_none());
    let listed = a.mds.readdir(&a.mds.handles.root_handle()).await.unwrap();
    assert!(listed.iter().all(|entry| entry.name != name));
}

/// A WRITE is answered before it is stored. A layout is for what is stored.
#[tokio::test(flavor = "multi_thread")]
async fn a_layout_has_what_was_written_before_it() {
    let [a] = nodes();
    let fh = a.open("f", b"old").await;
    a.mds.buffer_write(&fh, 0, b"new").await.unwrap();
    let there = &a.layout(&fh, READ).await.unwrap()[0];
    assert_eq!(a.read(there).await.unwrap(), b"new");
}

fn put(namespace_id: NamespaceId, tenant_id: OrgId, name: Option<&str>) -> WriteRequest {
    WriteRequest {
        who: Requester::unidentified(tenant_id),
        namespace_id,
        data: b"theirs".to_vec(),
        name: name.map(str::to_owned),
        conditional: None,
        workflow_ref: None,
        idempotency_key: None,
        comp_id_override: None,
        tier: None,
        surface: WriteSurface::S3,
        continues: None,
        content_type: None,
    }
}

/// An object that was replaced. The first one's id would do for nothing: the file
/// is known by it.
async fn nameless(gw: &InMemoryGateway) -> CompositionId {
    let mut ids = Vec::new();
    for _ in 0..3 {
        let stored = gw.write(put(NS, TENANT, Some("n"))).await;
        ids.push(stored.unwrap().composition_id);
    }
    ids[1]
}

/// The handle under which a client opens an object by its id.
fn handle(id: CompositionId) -> Fh {
    let mut fh = [0; 32];
    fh[..16].copy_from_slice(id.0.as_bytes());
    fh
}
