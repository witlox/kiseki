//! The POSIX verbs of the native service, over its TCP encoding. What one
//! server answers another one on the same log knows too.
#![allow(clippy::unwrap_used)]

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;

#[path = "common/hydrate.rs"]
#[allow(dead_code)]
mod hydrate;

use kiseki_chunk::store::ChunkStore;
use kiseki_chunk::AsyncChunkOps;
use kiseki_common::ids::{CompositionId, NamespaceId, NodeId, OrgId, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::node::{NamedChange, NodeCreate};
use kiseki_composition::HydratorRegistry;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::native::tcp_framed::dispatch::dispatch_verb;
use kiseki_gateway::native::tcp_framed::TcpFramedPrincipal;
use kiseki_gateway::native::{ServerImpl, SigningKeys};
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs_ops::NfsContext;
use kiseki_gateway::ops::{
    FileNow, FileRef, GatewayOps, ListedFile, ReadRequest, ReadResponse, ReadSurface, Sends,
    WriteRequest, WriteResponse, WriteSurface,
};
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::LogOps;
use kiseki_log::MemShardStore;
use kiseki_proto::native_contract::wire_tcp_framed::WireStatus;
use kiseki_proto::native_contract::ConnectionId;
use kiseki_proto::v1::native as np;
use np::{CreateMode, NodeKind};

const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(1));
const SHARD: ShardId = ShardId(uuid::Uuid::from_u128(1));
const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));
const OTHER: OrgId = OrgId(uuid::Uuid::from_u128(8));

/// A mount of one server.
#[derive(Clone)]
struct Mount {
    server: Arc<ServerImpl>,
    gateway: Arc<InMemoryGateway>,
    /// Whose certificate it has, and whose requests it says these are.
    cert: OrgId,
    tenant: OrgId,
    /// The idempotency key of every request; if none, each has its own.
    key: Option<Vec<u8>>,
}

/// Two servers on one log.
fn servers() -> [Mount; 2] {
    let log = Arc::new(MemShardStore::new());
    log.create_shard(SHARD, TENANT, NodeId(1), ShardConfig::default());
    let chunks: Arc<dyn AsyncChunkOps> = kiseki_chunk::arc_async(ChunkStore::new());
    [0, 1].map(|_| mount(&log, Arc::clone(&chunks), HashSet::new()))
}

fn mount(
    log: &Arc<MemShardStore>,
    chunks: Arc<dyn AsyncChunkOps>,
    workflow_ref_required: HashSet<OrgId>,
) -> Mount {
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
    let key = || SystemMasterKey::new([0; 32], KeyEpoch(1));
    let gw = InMemoryGateway::new(store, chunks, key()).with_tenant_keys(hydrate::tenant_keys());
    let gateway = Arc::new(gw);
    HydratorRegistry::new(gateway.compositions_handle(), Arc::clone(log) as _, None)
        .with_name_keys(hydrate::tenant_keys())
        .register(SHARD);
    let signing = Arc::new(SigningKeys::new(&key(), 60_000));
    let server = ServerImpl::new(Arc::clone(&gateway) as Arc<dyn GatewayOps>, signing)
        .with_workflow_ref_required(workflow_ref_required);
    Mount {
        server: Arc::new(server),
        gateway,
        cert: TENANT,
        tenant: TENANT,
        key: None,
    }
}

#[allow(clippy::unnecessary_wraps)] // As the field is.
fn root() -> Option<np::Node> {
    let kind = NodeKind::Root.into();
    Some(np::Node { kind, id: vec![] })
}

type Answer<T> = Result<T, String>;

impl Mount {
    #[allow(clippy::unnecessary_wraps)] // As the field is.
    fn control(&self) -> Option<np::ControlFields> {
        Some(np::ControlFields {
            tenant_id: Some(kiseki_proto::v1::OrgId {
                value: self.tenant.0.to_string(),
            }),
            idempotency_key: match &self.key {
                Some(key) => key.clone(),
                None => uuid::Uuid::new_v4().as_bytes().to_vec(),
            },
            ..Default::default()
        })
    }

    /// The answer, or the reason why not.
    async fn call<Q: serde::Serialize, A: serde::de::DeserializeOwned>(
        &self,
        verb: &str,
        req: &Q,
        bulk: &[u8],
    ) -> Answer<(A, Vec<u8>)> {
        let san = format!("spiffe://kiseki/tenant/{}", self.cert.0);
        let by = TcpFramedPrincipal::new(san.as_str(), ConnectionId(1));
        let meta = postcard::to_allocvec(req).unwrap();
        let (status, answer, data) = dispatch_verb(&self.server, &by, verb, &meta, bulk).await;
        match status {
            WireStatus::Ok => Ok((postcard::from_bytes(&answer).unwrap(), data)),
            _ => Err(String::from_utf8(answer).unwrap()),
        }
    }

    async fn lookup(&self, parent: Option<np::Node>, name: &str) -> Answer<np::Attr> {
        let req = np::PathLookupRequest {
            control: self.control(),
            namespace_id: ns(),
            parent,
            name: name.into(),
        };
        let (found, _): (np::PathLookupResponse, _) = self.call("path_lookup", &req, &[]).await?;
        Ok(found.attr.unwrap())
    }

    async fn create(
        &self,
        parent: Option<np::Node>,
        name: &str,
        mode: CreateMode,
        verifier: u8,
    ) -> Answer<np::Attr> {
        let req = np::CreateRequest {
            control: self.control(),
            namespace_id: ns(),
            parent,
            name: name.into(),
            mode: mode.into(),
            verifier: vec![verifier; 8],
        };
        let (done, _): (np::CreateResponse, _) = self.call("create", &req, &[]).await?;
        Ok(done.attr.unwrap())
    }

    async fn mkdir(&self, parent: Option<np::Node>, name: &str) -> Answer<np::Attr> {
        let req = np::MkdirRequest {
            control: self.control(),
            namespace_id: ns(),
            parent,
            name: name.into(),
        };
        let (done, _): (np::MkdirResponse, _) = self.call("mkdir", &req, &[]).await?;
        Ok(done.attr.unwrap())
    }

    async fn symlink(&self, name: &str, target: &str) -> Answer<np::Attr> {
        let req = np::SymlinkRequest {
            control: self.control(),
            namespace_id: ns(),
            parent: root(),
            name: name.into(),
            target: target.into(),
        };
        let (done, _): (np::SymlinkResponse, _) = self.call("symlink", &req, &[]).await?;
        Ok(done.attr.unwrap())
    }

    async fn readlink(&self, node: Option<np::Node>) -> Answer<String> {
        let req = np::ReadlinkRequest {
            control: self.control(),
            namespace_id: ns(),
            node,
        };
        let (read, _): (np::ReadlinkResponse, _) = self.call("readlink", &req, &[]).await?;
        Ok(read.target)
    }

    async fn unlink(&self, parent: Option<np::Node>, name: &str) -> Answer<()> {
        let req = np::UnlinkRequest {
            control: self.control(),
            namespace_id: ns(),
            parent,
            name: name.into(),
        };
        let done: (np::UnlinkResponse, _) = self.call("unlink", &req, &[]).await?;
        let _ = done;
        Ok(())
    }

    async fn rmdir(&self, parent: Option<np::Node>, name: &str) -> Answer<()> {
        let req = np::RmdirRequest {
            control: self.control(),
            namespace_id: ns(),
            parent,
            name: name.into(),
        };
        let done: (np::RmdirResponse, _) = self.call("rmdir", &req, &[]).await?;
        let _ = done;
        Ok(())
    }

    async fn rename(
        &self,
        (src_parent, from): (Option<np::Node>, &str),
        (dst_parent, to): (Option<np::Node>, &str),
    ) -> Answer<()> {
        let req = np::RenameRequest {
            control: self.control(),
            namespace_id: ns(),
            src_parent,
            src_name: from.into(),
            dst_parent,
            dst_name: to.into(),
        };
        let done: (np::RenameResponse, _) = self.call("rename_within_shard", &req, &[]).await?;
        let _ = done;
        Ok(())
    }

    async fn getattr(&self, node: Option<np::Node>) -> Answer<np::Attr> {
        let req = np::GetattrRequest {
            control: self.control(),
            namespace_id: ns(),
            node,
        };
        let (now, _): (np::GetattrResponse, _) = self.call("getattr", &req, &[]).await?;
        Ok(now.attr.unwrap())
    }

    async fn set_size(&self, node: Option<np::Node>, size: u64) -> Answer<np::Attr> {
        let req = np::SetattrRequest {
            control: self.control(),
            namespace_id: ns(),
            node,
            update: Some(np::AttrUpdate { size: Some(size) }),
        };
        let (now, _): (np::SetattrResponse, _) = self.call("setattr", &req, &[]).await?;
        Ok(now.attr.unwrap())
    }

    async fn write(
        &self,
        node: Option<np::Node>,
        offset: u64,
        data: &[u8],
        stable: bool,
    ) -> Answer<Vec<u8>> {
        let req = np::WriteRequest {
            control: self.control(),
            namespace_id: ns(),
            node,
            offset,
            data: vec![],
            stable,
        };
        let (written, _): (np::WriteResponse, _) = self.call("write", &req, data).await?;
        Ok(written.verifier)
    }

    async fn fsync(&self, node: Option<np::Node>) -> Answer<Vec<u8>> {
        let req = np::FsyncRequest {
            control: self.control(),
            namespace_id: ns(),
            node,
        };
        let (synced, _): (np::FsyncResponse, _) = self.call("fsync", &req, &[]).await?;
        Ok(synced.verifier)
    }

    async fn read(&self, node: Option<np::Node>, offset: u64, length: u64) -> Answer<Vec<u8>> {
        let req = np::ReadRequest {
            control: self.control(),
            namespace_id: ns(),
            node,
            offset,
            length,
        };
        let (read, data): (np::ReadResponse, _) = self.call("read", &req, &[]).await?;
        assert!(read.data.is_empty(), "the bytes come beside it");
        Ok(data)
    }

    async fn page(&self, node: Option<np::Node>, after: &str) -> Answer<np::ReadDirResponse> {
        let req = np::ReadDirRequest {
            control: self.control(),
            namespace_id: ns(),
            node,
            after: after.into(),
        };
        Ok(self.call("read_dir", &req, &[]).await?.0)
    }

    async fn list(&self, node: Option<np::Node>) -> Vec<(String, NodeKind)> {
        let page = self.page(node, "").await.unwrap();
        assert!(!page.more);
        let entry = |e: np::ReadDirEntry| (e.name, e.node.unwrap().kind());
        page.entries.into_iter().map(entry).collect()
    }
}

#[allow(clippy::unnecessary_wraps)] // As the field is.
fn ns() -> Option<kiseki_proto::v1::NamespaceId> {
    Some(kiseki_proto::v1::NamespaceId {
        value: NS.0.to_string(),
    })
}

fn is<T: std::fmt::Debug>(answer: Answer<T>, reason: &str) {
    assert_eq!(answer.unwrap_err(), reason);
}

/// @lemma I-V3. A file, a directory and a symlink that one server made are
/// there on the other one at once, as the same nodes.
#[tokio::test(flavor = "multi_thread")]
async fn what_one_server_makes_the_other_one_has() {
    let [here, there] = servers();
    let dir = here.mkdir(root(), "dir").await.unwrap().node;
    let file = here.create(dir.clone(), "file", CreateMode::Open, 0).await;
    let file = file.unwrap();
    assert_eq!(file.size, 0);
    let link = here.symlink("link", "dir/file").await.unwrap().node;

    assert_eq!(there.lookup(root(), "dir").await.unwrap().node, dir);
    let found = there.lookup(dir.clone(), "file").await.unwrap();
    assert_eq!(found.node, file.node);
    assert_eq!(there.readlink(link.clone()).await.unwrap(), "dir/file");
    assert_eq!(
        there.list(root()).await,
        [
            ("dir".into(), NodeKind::Directory),
            ("link".into(), NodeKind::Symlink)
        ]
    );
    let inside = [("file".into(), NodeKind::File)];
    assert_eq!(there.list(dir.clone()).await, inside);

    // It is the same node under another name.
    let to = (root(), "moved");
    here.rename((dir.clone(), "file"), to).await.unwrap();
    is(there.lookup(dir.clone(), "file").await, "ENOENT");
    let moved = there.lookup(root(), "moved").await.unwrap();
    assert_eq!(moved.node, file.node);

    there.rmdir(root(), "dir").await.unwrap();
    is(here.lookup(root(), "dir").await, "ENOENT");
    is(here.list_of(dir).await, "ESTALE");
    there.unlink(root(), "moved").await.unwrap();
    is(here.getattr(file.node).await, "ESTALE");
    there.unlink(root(), "link").await.unwrap();
    is(here.readlink(link).await, "ESTALE");
}

impl Mount {
    async fn list_of(&self, node: Option<np::Node>) -> Answer<usize> {
        Ok(self.page(node, "").await?.entries.len())
    }
}

/// @lemma I-V3. What was synced on one server is read on the other one, and
/// what each of them wrote stays.
#[tokio::test(flavor = "multi_thread")]
async fn ranges_written_through_two_servers_are_all_there() {
    let [here, there] = servers();
    let made = here.create(root(), "f", CreateMode::Open, 0).await.unwrap();
    let f = || made.node.clone();
    let before = here.write(f(), 0, b"0123456789", false).await.unwrap();
    assert_eq!(there.read(f(), 0, 99).await.unwrap(), b"", "not synced");
    assert_eq!(here.fsync(f()).await.unwrap(), before);
    assert_eq!(there.read(f(), 0, 99).await.unwrap(), b"0123456789");
    assert_eq!(there.read(f(), 8, 1).await.unwrap(), b"8");

    let stored = there.getattr(f()).await.unwrap();
    assert_eq!((stored.size, stored.version), {
        let same = here.getattr(f()).await.unwrap();
        (10, same.version)
    });
    assert_ne!(stored.version, made.version);

    here.write(f(), 0, b"A", false).await.unwrap();
    there.write(f(), 9, b"B+", true).await.unwrap();
    assert_eq!(here.fsync(f()).await.unwrap(), before);
    // A server tells of what it holds itself.
    assert_eq!(here.getattr(f()).await.unwrap().size, 11);
    assert_eq!(there.read(f(), 0, 99).await.unwrap(), b"A12345678B+");
    assert_eq!(there.set_size(f(), 3).await.unwrap().size, 3);
    assert_eq!(here.read(f(), 0, 99).await.unwrap(), b"A12");
    assert_ne!(here.getattr(f()).await.unwrap().version, stored.version);
}

/// A create that is sent again finds what it made; another one is refused.
#[tokio::test(flavor = "multi_thread")]
async fn an_exclusive_create_is_known_when_it_is_repeated() {
    let [here, there] = servers();
    let made = here.create(root(), "f", CreateMode::Exclusive, 1).await;
    let made = made.unwrap();
    let again = there.create(root(), "f", CreateMode::Exclusive, 1).await;
    assert_eq!(again.unwrap().node, made.node);
    let other = there.create(root(), "f", CreateMode::Exclusive, 2).await;
    is(other, "EEXIST");

    here.write(made.node.clone(), 0, b"data", true)
        .await
        .unwrap();
    let open = there.create(root(), "f", CreateMode::Open, 0).await;
    assert_eq!(open.unwrap().size, 4);
    let cut = there.create(root(), "f", CreateMode::Truncate, 0).await;
    assert_eq!(cut.unwrap().size, 0);
    assert_eq!(here.read(made.node, 0, 9).await.unwrap(), b"");
}

/// Each refusal says why, and no name is in it.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_says_why() {
    let [m, _] = servers();
    let dir = m.mkdir(root(), "dir").await.unwrap().node;
    let file = m.create(dir.clone(), "file", CreateMode::Open, 0).await;
    let file = file.unwrap().node;
    let link = m.symlink("link", "x").await.unwrap().node;

    is(m.mkdir(root(), "dir").await, "EEXIST");
    is(m.symlink("dir", "x").await, "EEXIST");
    let open = m.create(root(), "dir", CreateMode::Open, 0).await;
    is(open, "EEXIST");
    is(m.unlink(root(), "dir").await, "EISDIR");
    is(m.rmdir(root(), "dir").await, "ENOTEMPTY");
    is(m.rmdir(dir.clone(), "file").await, "ENOTDIR");
    is(m.unlink(dir.clone(), "none").await, "ENOENT");
    is(m.lookup(file.clone(), "x").await, "ENOTDIR");
    is(m.list_of(file.clone()).await, "ENOTDIR");
    is(m.read(dir.clone(), 0, 1).await, "EISDIR");
    is(m.write(root(), 0, b"x", true).await, "EISDIR");
    is(m.write(link.clone(), 0, b"x", true).await, "EINVAL");
    is(m.set_size(dir.clone(), 0).await, "EISDIR");
    is(m.readlink(file.clone()).await, "EINVAL");
    is(m.lookup(root(), "..").await, "EINVAL");
    is(m.lookup(root(), "a/b").await, "EINVAL");
    is(m.mkdir(root(), &"n".repeat(256)).await, "ENAMETOOLONG");
    let far = m.write(file.clone(), u64::from(u32::MAX), b"x", true);
    is(far.await, "EFBIG");
    // `mv` copies a directory that has something in it.
    let moved = m.rename((root(), "dir"), (root(), "dir2")).await;
    is(moved, "EXDEV");
    let none = Some(np::Node {
        kind: NodeKind::File.into(),
        id: vec![9; 16],
    });
    is(m.getattr(none.clone()).await, "ESTALE");
    is(m.write(none, 0, b"x", true).await, "ESTALE");
    is(m.getattr(None).await, "EINVAL");
    // The kind has to be the right one.
    let wrong = |kind: NodeKind| {
        file.clone().map(|n| np::Node {
            kind: kind.into(),
            ..n
        })
    };
    is(m.list_of(wrong(NodeKind::Directory)).await, "ESTALE");
    is(m.readlink(wrong(NodeKind::Symlink)).await, "ESTALE");
    is(m.getattr(wrong(NodeKind::Unspecified)).await, "EINVAL");
}

/// @lemma I-T1. Another tenant gets nothing with its own certificate and
/// request, and with another's name in the request it is not let in.
#[tokio::test(flavor = "multi_thread")]
async fn another_tenant_gets_nothing() {
    let [owner, _] = servers();
    let file = owner.create(root(), "f", CreateMode::Open, 0).await;
    let file = file.unwrap().node;
    owner.write(file.clone(), 0, b"secret", true).await.unwrap();

    let foreign = Mount {
        cert: OTHER,
        tenant: OTHER,
        ..owner.clone()
    };
    is(foreign.lookup(root(), "f").await, "ENOENT");
    is(foreign.getattr(root()).await, "ENOENT");
    is(foreign.getattr(file.clone()).await, "ENOENT");
    is(foreign.read(file.clone(), 0, 9).await, "ENOENT");
    is(foreign.list_of(root()).await, "ENOENT");
    is(foreign.write(file.clone(), 0, b"x", false).await, "ENOENT");
    is(foreign.write(file.clone(), 0, b"x", true).await, "ENOENT");
    is(foreign.fsync(file.clone()).await, "ENOENT");
    is(foreign.set_size(file.clone(), 0).await, "ENOENT");
    is(foreign.unlink(root(), "f").await, "ENOENT");
    is(foreign.mkdir(root(), "d").await, "ENOENT");
    let made = foreign.create(root(), "g", CreateMode::Open, 0).await;
    is(made, "ENOENT");
    let to = (root(), "g");
    is(foreign.rename((root(), "f"), to).await, "ENOENT");

    let liar = Mount {
        cert: OTHER,
        ..owner.clone()
    };
    let refused = liar.read(file.clone(), 0, 9).await.unwrap_err();
    assert!(refused.contains("san_payload_tenant_mismatch"), "{refused}");
    let refused = liar.unlink(root(), "f").await.unwrap_err();
    assert!(refused.contains("san_payload_tenant_mismatch"), "{refused}");
    assert_eq!(owner.read(file, 0, 9).await.unwrap(), b"secret");
}

/// NFS and the verbs share what clients wrote and did not sync yet.
#[tokio::test(flavor = "multi_thread")]
async fn nfs_on_the_same_server_sees_what_a_mount_wrote() {
    let [m, _] = servers();
    let gateway = Arc::clone(&m.gateway) as Arc<dyn GatewayOps>;
    let nfs = Arc::new(NfsContext::new(NfsGateway::new(gateway), TENANT, NS));
    m.server.files().insert(Arc::clone(&nfs));
    let file = m.create(root(), "f", CreateMode::Open, 0).await;
    let file = file.unwrap().node;
    m.write(file.clone(), 0, b"mount", false).await.unwrap();
    let (fh, _) = nfs.lookup_by_name("f").await.unwrap().unwrap();
    assert_eq!(nfs.read(&fh, 0, 9).await.unwrap().data, b"mount");
    nfs.buffer_write(&fh, 5, b"+nfs").await.unwrap();
    assert_eq!(m.read(file, 0, 99).await.unwrap(), b"mount+nfs");
}

/// An object without a name is no file: nothing lists it or leads to it.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_without_a_name_is_not_listed() {
    let [m, _] = servers();
    let object = WriteRequest {
        tenant_id: TENANT,
        namespace_id: NS,
        data: b"x".to_vec(),
        name: None,
        conditional: None,
        workflow_ref: None,
        idempotency_key: None,
        forwarded_from_node: None,
        comp_id_override: None,
        tier: None,
        surface: WriteSurface::Nfs,
        continues: None,
        content_type: None,
    };
    let id = m.gateway.write(object).await.unwrap().composition_id;
    assert_eq!(m.list(root()).await, []);
    is(m.lookup(root(), &id.0.to_string()).await, "ENOENT");
}

/// A large directory comes in parts, each name once and in order.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_directory_comes_in_parts() {
    let [m, _] = servers();
    let nfs = NfsContext::new(NfsGateway::new(Arc::clone(&m.gateway)), TENANT, NS);
    let names: Vec<_> = (0..8200).map(|i| format!("{i:05}")).collect();
    let made = names.iter().map(|n| nfs.symlink(n.as_str(), "x"));
    for made in futures::future::join_all(made).await {
        made.unwrap();
    }
    let first = m.page(root(), "").await.unwrap();
    assert!(first.more);
    let last = first.entries.last().unwrap().name.clone();
    let second = m.page(root(), &last).await.unwrap();
    assert!(!second.more);
    let all = first.entries.into_iter().chain(second.entries);
    assert_eq!(all.map(|e| e.name).collect::<Vec<_>>(), names);
}

/// I-NG19: a tenant that requires `workflow_ref` has each change without one
/// refused. A read needs none.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_needs_its_workflow_ref() {
    let log = Arc::new(MemShardStore::new());
    log.create_shard(SHARD, TENANT, NodeId(1), ShardConfig::default());
    let chunks: Arc<dyn AsyncChunkOps> = kiseki_chunk::arc_async(ChunkStore::new());
    let m = mount(&log, chunks, HashSet::from([TENANT]));
    let file = Some(np::Node {
        kind: NodeKind::File.into(),
        id: vec![9; 16],
    });
    let from = || (root(), "a");
    let refused = [
        m.create(root(), "f", CreateMode::Open, 0).await.err(),
        m.mkdir(root(), "d").await.err(),
        m.symlink("l", "x").await.err(),
        m.unlink(root(), "f").await.err(),
        m.rmdir(root(), "d").await.err(),
        m.rename(from(), (root(), "b")).await.err(),
        m.write(file.clone(), 0, b"x", false).await.err(),
        m.set_size(file, 0).await.err(),
    ];
    for refused in refused {
        let why = refused.unwrap();
        assert!(why.starts_with("workflow_ref_required"), "{why}");
    }
    assert_eq!(m.list(root()).await, []);
}

/// The real gateway, with answers that get lost once.
struct Lossy {
    inner: Arc<InMemoryGateway>,
    /// The floor after the next stored write is not reached.
    floor_after_write: AtomicBool,
    armed: AtomicBool,
    /// The next node is made, and the answer is "ask again".
    create_unanswered: AtomicBool,
}

#[async_trait::async_trait]
impl GatewayOps for Lossy {
    async fn fsync_pending(&self) -> Result<(), GatewayError> {
        self.inner.fsync_pending().await
    }
    async fn read(&self, req: ReadRequest) -> Result<ReadResponse, GatewayError> {
        self.inner.read(req).await
    }
    async fn write(&self, req: WriteRequest) -> Result<WriteResponse, GatewayError> {
        let done = self.inner.write(req).await;
        if done.is_ok() && self.floor_after_write.swap(false, SeqCst) {
            self.armed.store(true, SeqCst);
        }
        done
    }
    async fn list(
        &self,
        t: OrgId,
        n: NamespaceId,
    ) -> Result<Vec<(CompositionId, u64)>, GatewayError> {
        self.inner.list(t, n).await
    }
    async fn delete(&self, t: OrgId, n: NamespaceId, c: CompositionId) -> Result<(), GatewayError> {
        self.inner.delete(t, n, c).await
    }
    async fn posix_read_floor(&self, n: NamespaceId) -> Result<(), GatewayError> {
        if self.armed.swap(false, SeqCst) {
            return Err(GatewayError::ServiceUnavailable("no leader".into()));
        }
        self.inner.posix_read_floor(n).await
    }
    async fn posix_namespace(&self, t: OrgId, n: NamespaceId) -> Result<(), GatewayError> {
        self.inner.posix_namespace(t, n).await
    }
    async fn names_readable(&self, n: NamespaceId) -> Result<(), GatewayError> {
        self.inner.names_readable(n).await
    }
    async fn change_name(&self, t: OrgId, c: NamedChange, s: &Sends) -> Result<(), GatewayError> {
        self.inner.change_name(t, c, s).await
    }
    fn outcome(&self, change: uuid::Uuid) -> Option<bool> {
        self.inner.outcome(change)
    }
    async fn file_now(
        &self,
        t: OrgId,
        n: NamespaceId,
        w: FileRef<'_>,
        s: ReadSurface,
    ) -> Result<Option<FileNow>, GatewayError> {
        self.inner.file_now(t, n, w, s).await
    }
    async fn list_files(&self, t: OrgId, n: NamespaceId) -> Result<Vec<ListedFile>, GatewayError> {
        self.inner.list_files(t, n).await
    }
    async fn create_node(
        &self,
        t: OrgId,
        n: NamespaceId,
        name: &str,
        node: NodeCreate,
    ) -> Result<CompositionId, GatewayError> {
        let made = self.inner.create_node(t, n, name, node).await?;
        if self.create_unanswered.swap(false, SeqCst) {
            return Err(GatewayError::ServiceUnavailable("no answer".into()));
        }
        Ok(made)
    }
}

/// `m` behind a gateway that loses answers.
fn lossy(m: &Mount) -> (Mount, Arc<Lossy>) {
    let gw = Arc::new(Lossy {
        inner: Arc::clone(&m.gateway),
        floor_after_write: AtomicBool::new(false),
        armed: AtomicBool::new(false),
        create_unanswered: AtomicBool::new(false),
    });
    let key = SystemMasterKey::new([0; 32], KeyEpoch(1));
    let signing = Arc::new(SigningKeys::new(&key, 60_000));
    let server = ServerImpl::new(Arc::clone(&gw) as Arc<dyn GatewayOps>, signing);
    let server = Arc::new(server);
    (
        Mount {
            server,
            ..m.clone()
        },
        gw,
    )
}

/// I-T1: another tenant's namespace is answered as one that is nowhere.
#[tokio::test(flavor = "multi_thread")]
async fn a_foreign_namespace_is_answered_as_an_absent_one() {
    let [m, _] = servers();
    let rival = Mount {
        cert: OTHER,
        tenant: OTHER,
        ..m
    };
    for ns in [NS.0.as_u128(), 77] {
        let value = uuid::Uuid::from_u128(ns).to_string();
        let req = np::GetattrRequest {
            control: rival.control(),
            namespace_id: Some(kiseki_proto::v1::NamespaceId { value }),
            node: root(),
        };
        let answer = rival.call::<_, np::GetattrResponse>("getattr", &req, &[]);
        is(answer.await, "ENOENT");
    }
}

/// G50: a lookup knows of an unsynced write what `getattr` does.
#[tokio::test(flavor = "multi_thread")]
async fn a_lookup_knows_what_was_written_here() {
    let [m, _] = servers();
    let f = m
        .create(root(), "f", CreateMode::Open, 0)
        .await
        .unwrap()
        .node;
    m.write(f.clone(), 0, b"0123456789", false).await.unwrap();
    let looked = m.lookup(root(), "f").await.unwrap();
    let got = m.getattr(f).await.unwrap();
    assert_eq!((looked.size, looked.version), (10, got.version));
}

/// A file that was cut is not cut again because the answer is unsure: what
/// another client wrote since stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_that_was_made_is_never_asked_for_again() {
    let [m, other] = servers();
    let (m, gw) = lossy(&m);
    let f = m
        .create(root(), "f", CreateMode::Open, 0)
        .await
        .unwrap()
        .node;
    m.write(f.clone(), 0, b"old", true).await.unwrap();
    gw.floor_after_write.store(true, SeqCst);
    assert_eq!(m.set_size(f.clone(), 1).await.unwrap().size, 1);
    assert_eq!(other.read(f.clone(), 0, 9).await.unwrap(), b"o");
    gw.floor_after_write.store(true, SeqCst);
    let cut = m
        .create(root(), "f", CreateMode::Truncate, 0)
        .await
        .unwrap();
    assert_eq!((cut.size, cut.node), (0, f.clone()));
    assert_eq!(other.read(f, 0, 9).await.unwrap(), b"");
}

/// A directory or a symlink that was made without an answer is there for the
/// request when it is sent again, and for no other one.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_mkdir_finds_what_it_made() {
    let [m, _] = servers();
    let (m, gw) = lossy(&m);
    let same = Mount {
        key: Some(vec![1; 8]),
        ..m.clone()
    };
    gw.create_unanswered.store(true, SeqCst);
    is(same.mkdir(root(), "d").await, "EAGAIN");
    same.mkdir(root(), "d").await.unwrap();
    is(m.mkdir(root(), "d").await, "EEXIST");
    gw.create_unanswered.store(true, SeqCst);
    is(same.symlink("l", "x").await, "EAGAIN");
    same.symlink("l", "x").await.unwrap();
    is(m.symlink("l", "x").await, "EEXIST");
}

/// An unsynced write of a mount that is gone does not come back over a stable
/// one that was made after it, whoever has it stored. A mount that is not gone
/// sees that it must write again.
#[tokio::test(flavor = "multi_thread")]
async fn an_old_unsynced_write_does_not_replace_a_later_one() {
    let [here, there] = servers();
    for by in ["getattr", "read", "write"] {
        let f = here.create(root(), by, CreateMode::Open, 0).await;
        let f = f.unwrap().node;
        let before = here.write(f.clone(), 0, b"A", false).await.unwrap();
        there.write(f.clone(), 0, b"B", true).await.unwrap();
        match by {
            "getattr" => drop(here.getattr(f.clone()).await.unwrap()),
            "read" => assert_eq!(here.read(f.clone(), 0, 9).await.unwrap(), b"B"),
            _ => drop(here.write(f.clone(), 1, b"C", true).await.unwrap()),
        }
        let now = there.read(f.clone(), 0, 9).await.unwrap();
        assert_eq!(now, if by == "write" { &b"BC"[..] } else { b"B" }, "{by}");
        assert_ne!(here.fsync(f).await.unwrap(), before, "{by}");
    }
}

/// rename(2).
#[tokio::test(flavor = "multi_thread")]
async fn a_file_and_a_directory_do_not_replace_each_other() {
    let [m, _] = servers();
    m.mkdir(root(), "d").await.unwrap();
    m.create(root(), "f", CreateMode::Open, 0).await.unwrap();
    is(m.rename((root(), "f"), (root(), "d")).await, "EISDIR");
    is(m.rename((root(), "d"), (root(), "f")).await, "ENOTDIR");
    is(m.symlink("l", "").await, "ENOENT");
    is(m.symlink("l", "a\0b").await, "EINVAL");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_namespace_keeps_its_names() {
    let [m, _] = servers();
    m.create(root(), "f", CreateMode::Open, 0).await.unwrap();
    m.create(root(), "g", CreateMode::Open, 0).await.unwrap();
    m.gateway
        .add_namespace(kiseki_composition::namespace::Namespace {
            id: NS,
            tenant_id: TENANT,
            shard_id: SHARD,
            read_only: true,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),
            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        })
        .await;
    is(m.create(root(), "h", CreateMode::Open, 0).await, "EROFS");
    is(m.rename((root(), "f"), (root(), "x")).await, "EROFS");
    is(m.unlink(root(), "g").await, "EROFS");
    let names = m.list(root()).await.into_iter().map(|(name, _)| name);
    assert_eq!(names.collect::<Vec<_>>(), ["f", "g"]);
}

#[derive(Default)]
struct Shreddable(AtomicBool);

#[async_trait::async_trait]
impl kiseki_gateway::tenant_key_cache::TenantKeyFetcher for Shreddable {
    async fn fetch(
        &self,
        _: OrgId,
    ) -> Result<
        kiseki_gateway::tenant_key_cache::TenantKeyMaterial,
        kiseki_composition::sealing::DeltaCodecError,
    > {
        if self.0.load(SeqCst) {
            return Err(kiseki_composition::sealing::DeltaCodecError::TenantShredded);
        }
        let keks = std::collections::BTreeMap::from([(1, [1; 32])]);
        kiseki_gateway::tenant_key_cache::TenantKeyMaterial::new(keks, [2; 32])
    }
}

/// I-L7.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_learns_of_the_shred_wipes() {
    use kiseki_gateway::tenant_key_cache::TenantKeyCache;
    let source = Arc::new(Shreddable::default());
    let cache = || {
        let ring = Arc::new(kiseki_gateway::master_keys::MasterKeyRing::single(
            SystemMasterKey::new([0; 32], KeyEpoch(1)),
        ));
        Arc::new(TenantKeyCache::new(
            Arc::clone(&source) as _,
            Arc::new(move || Some(Arc::clone(&ring))),
            std::time::Duration::from_secs(5),
        ))
    };
    let log = Arc::new(MemShardStore::new());
    log.create_shard(SHARD, TENANT, NodeId(1), ShardConfig::default());
    let store = CompositionStore::new().with_log(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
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
    let key = || SystemMasterKey::new([0; 32], KeyEpoch(1));
    let keys = cache();
    let gw = InMemoryGateway::new(store, kiseki_chunk::arc_async(ChunkStore::new()), key())
        .with_tenant_keys(Arc::clone(&keys));
    let gateway = Arc::new(gw);
    HydratorRegistry::new(gateway.compositions_handle(), Arc::clone(&log) as _, None)
        .with_name_keys(keys)
        .register(SHARD);
    let signing = Arc::new(SigningKeys::new(&key(), 60_000));
    let server = Arc::new(ServerImpl::new(
        Arc::clone(&gateway) as Arc<dyn GatewayOps>,
        signing,
    ));
    let m = Mount {
        server,
        gateway,
        cert: TENANT,
        tenant: TENANT,
        key: None,
    };
    let dynamic = Arc::clone(&m.gateway) as Arc<dyn GatewayOps>;
    let files = Arc::new(NfsContext::new(NfsGateway::new(dynamic), TENANT, NS));
    m.server.files().insert(Arc::clone(&files));
    let f = m
        .create(root(), "f", CreateMode::Open, 0)
        .await
        .unwrap()
        .node;
    m.write(f.clone(), 0, b"in clear", false).await.unwrap();
    assert!(files.holds_clear_text());
    source.0.store(true, SeqCst);
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    is(m.read(f, 0, 9).await, "EKEYREVOKED");
    assert!(!files.holds_clear_text());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_largest_read_fits_into_a_grpc_message() {
    use kiseki_gateway::native::grpc::GrpcAdapter;
    use kiseki_proto::native_contract::GRPC_MAX_MESSAGE;
    use np::gateway_data_service_client::GatewayDataServiceClient;
    use np::gateway_data_service_server::GatewayDataServiceServer;
    const MAX: usize = 64 * 1024 * 1024;
    let [m, _] = servers();
    let f = m
        .create(root(), "f", CreateMode::Open, 0)
        .await
        .unwrap()
        .node;
    m.set_size(f.clone(), MAX as u64 + 1).await.unwrap();
    assert_eq!(m.read(f.clone(), 0, u64::MAX).await.unwrap().len(), MAX);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let service = GatewayDataServiceServer::new(GrpcAdapter::new(Arc::clone(&m.server)))
        .max_decoding_message_size(GRPC_MAX_MESSAGE)
        .max_encoding_message_size(GRPC_MAX_MESSAGE);
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(service)
            .serve_with_incoming(incoming),
    );
    let mut client = GatewayDataServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap()
        .max_decoding_message_size(GRPC_MAX_MESSAGE);
    let req = np::ReadRequest {
        control: m.control(),
        namespace_id: ns(),
        node: f.clone(),
        offset: 0,
        length: u64::MAX,
    };
    let most = client.read(req).await;
    assert_eq!(most.unwrap().into_inner().data.len(), MAX);
}
