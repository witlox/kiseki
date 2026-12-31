//! The POSIX verbs of the native service, over its TCP encoding. What one
//! server answers another one on the same log knows too.
#![allow(clippy::unwrap_used)]

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;

#[path = "common/hydrate.rs"]
#[allow(dead_code)]
mod hydrate;
#[path = "common/lists.rs"]
mod lists;

use kiseki_chunk::store::ChunkStore;
use kiseki_chunk::AsyncChunkOps;
use kiseki_common::ids::{CompositionId, NamespaceId, NodeId, OrgId, ShardId};
use kiseki_common::rights::view::View;
use kiseki_common::rights::{Groups, Identity, Requester, Rights};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::node::{NamedChange, NodeCreate};
use kiseki_composition::HydratorRegistry;
use kiseki_control::cache_policy::InForce;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::cache_rules::{CacheRules, CannotTell};
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::native::tcp_framed::dispatch::dispatch_verb;
use kiseki_gateway::native::tcp_framed::TcpFramedPrincipal;
use kiseki_gateway::native::{ServerImpl, SigningKeys};
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs_ops::NfsContext;
use kiseki_gateway::ops::{
    Directory, FileList, FileNow, FileRef, GatewayOps, ListedFile, NewRights, ReadRequest,
    ReadResponse, ReadSurface, RightsChange, Sends, Tells, WriteRequest, WriteResponse,
    WriteSurface,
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
            ..np::CreateRequest::default()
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
            ..np::MkdirRequest::default()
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
            update: Some(np::AttrUpdate {
                size: Some(size),
                ..np::AttrUpdate::default()
            }),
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

    async fn access(&self, node: Option<np::Node>) -> Answer<u32> {
        let req = np::AccessRequest {
            control: self.control(),
            namespace_id: ns(),
            node,
        };
        let (answer, _): (np::AccessResponse, _) = self.call("access", &req, &[]).await?;
        Ok(answer.granted)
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

/// @lemma I-Acc2, I-Acc5. A native request names nobody yet, so what is for anyone
/// counts. Whoever may only put something in is told what they made, and nothing else.
#[tokio::test(flavor = "multi_thread")]
async fn a_mount_is_shown_what_its_user_may_see() {
    use kiseki_common::rights::{Right, Who};
    use lists::{entry, ALL_OF_IT};
    let [m, _] = servers();
    let shown = m.create(root(), "shown", CreateMode::Open, 0).await;
    let link = m.symlink("link", "target").await.unwrap().node;
    let anyone = |right| entry(Who::Anyone, right, ALL_OF_IT);
    let lets = [Right::Pass, Right::Add, Right::Write].map(anyone);
    let rights = lists::Kept::stored(lets.to_vec());
    m.gateway.set_rights_source(Arc::clone(&rights) as _);

    let made = m.create(root(), "f", CreateMode::Exclusive, 1).await;
    let f = made.unwrap().node;
    let made_f = f.clone();
    assert_eq!(m.set_size(f.clone(), 5).await.unwrap().size, 5);
    for node in [f, shown.unwrap().node] {
        is(m.getattr(node.clone()).await, "ESTALE");
        is(m.read(node, 0, 9).await, "ESTALE");
    }
    let of = made_f.clone();
    is(m.version_now(of.clone()).await, "ESTALE");
    is(m.read_version(of, (0, 0), None).await, "ESTALE");
    is(m.readlink(link.clone()).await, "ESTALE");
    is(m.lookup(root(), "f").await, "ENOENT");
    is(m.list_of(root()).await, "EACCES");

    let sees = [Right::Pass, Right::List].map(anyone);
    let stored = kiseki_common::rights::Source::Stored;
    rights.set(Some((sees.to_vec(), stored)));
    assert_eq!(m.lookup(root(), "shown").await.unwrap().size, 0);
    assert_eq!(m.list(root()).await.len(), 3);
    is(m.readlink(link).await, "EACCES");
    let shown = m.lookup(root(), "f").await.unwrap().node;
    is(m.read(shown.clone(), 0, 9).await, "EACCES");
    // Who may see that it is there gets no version of its content, with bytes or without: a cache
    // goes on with what it has for as long as it gets one.
    is(m.version_now(shown.clone()).await, "EACCES");
    for length in [0, 9] {
        let version = m.read_version(shown.clone(), (0, length), None);
        is(version.await, "EACCES");
    }
    // MODIFY and EXTEND: it was made while anyone could write.
    assert_eq!(m.access(shown.clone()).await.unwrap(), 0x0C);
    // A directory READ, LOOKUP and EXECUTE: `list` and `pass`.
    assert_eq!(m.access(root()).await.unwrap(), 0x23);
    rights.set(Some((lets.to_vec(), stored)));
    is(m.access(shown).await, "ESTALE");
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
    let content = foreign.read_version(file.clone(), (0, 9), None).await;
    is(content.map(|(_, data)| data), "ENOENT");
    let version = foreign.version_now(file.clone()).await;
    is(version.map(|(version, _)| version), "ENOENT");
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
    let refused = liar.version_now(file.clone()).await.unwrap_err();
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
    let nfs = Arc::new(NfsContext::new(
        NfsGateway::new(gateway),
        Requester::unidentified(TENANT),
        NS,
    ));
    m.server.files().insert(&nfs);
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
    let write = || WriteRequest {
        name: Some("f".into()),
        surface: WriteSurface::Nfs,
        ..WriteRequest::new(Requester::unidentified(TENANT), NS, b"x".to_vec())
    };
    let id = m.gateway.write(write()).await.unwrap().composition_id;
    m.gateway.write(write()).await.unwrap();
    let listed = m.list(root()).await;
    assert_eq!(listed.len(), 1, "{listed:?}");
    is(m.lookup(root(), &id.0.to_string()).await, "ENOENT");
}

/// A large directory comes in parts, each name once and in order.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_directory_comes_in_parts() {
    let [m, _] = servers();
    let nfs = NfsContext::new(
        NfsGateway::new(Arc::clone(&m.gateway)),
        Requester::unidentified(TENANT),
        NS,
    );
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
    /// The next write is made, and the answer is "ask again".
    write_unanswered: AtomicBool,
    /// The next change of a name is made, and the answer is "ask again".
    change_unanswered: AtomicBool,
    /// Who asked for each write, and what it had.
    asked: Mutex<Vec<(Requester, Vec<u8>)>>,
    /// The next write says that it is here, and waits to be let on.
    held_up: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    /// Somebody who may not write.
    refused: Mutex<Option<Requester>>,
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
        if self.refused.lock().unwrap().as_ref() == Some(&req.who) {
            return Err(GatewayError::ReadOnlyNamespace);
        }
        let held_up = self.held_up.lock().unwrap().take();
        if let Some((here, go_on)) = held_up {
            here.send(()).unwrap();
            go_on.await.unwrap();
        }
        let asked = (req.who.clone(), req.data.clone());
        self.asked.lock().unwrap().push(asked);
        let done = self.inner.write(req).await;
        if done.is_ok() && self.write_unanswered.swap(false, SeqCst) {
            return Err(GatewayError::ServiceUnavailable("no answer".into()));
        }
        if done.is_ok() && self.floor_after_write.swap(false, SeqCst) {
            self.armed.store(true, SeqCst);
        }
        done
    }
    async fn list(
        &self,
        t: &Requester,
        n: NamespaceId,
    ) -> Result<Vec<(CompositionId, u64)>, GatewayError> {
        self.inner.list(t, n).await
    }
    async fn delete(
        &self,
        t: &Requester,
        n: NamespaceId,
        c: CompositionId,
    ) -> Result<(), GatewayError> {
        self.inner.delete(t, n, c).await
    }
    async fn posix_read_floor(&self, n: NamespaceId) -> Result<(), GatewayError> {
        if self.armed.swap(false, SeqCst) {
            return Err(GatewayError::ServiceUnavailable("no leader".into()));
        }
        self.inner.posix_read_floor(n).await
    }
    async fn posix_namespace(&self, t: &Requester, n: NamespaceId) -> Result<(), GatewayError> {
        self.inner.posix_namespace(t, n).await
    }
    async fn names_readable(&self, n: NamespaceId) -> Result<(), GatewayError> {
        self.inner.names_readable(n).await
    }
    async fn change_name(
        &self,
        t: &Requester,
        c: NamedChange,
        s: &Sends,
    ) -> Result<(), GatewayError> {
        self.inner.change_name(t, c, s).await?;
        if self.change_unanswered.swap(false, SeqCst) {
            return Err(GatewayError::ServiceUnavailable("no answer".into()));
        }
        Ok(())
    }
    fn outcome(&self, change: uuid::Uuid) -> Option<bool> {
        self.inner.outcome(change)
    }
    async fn file_now(
        &self,
        t: &Requester,
        n: NamespaceId,
        w: FileRef<'_>,
        s: ReadSurface,
        tells: Tells,
    ) -> Result<Option<FileNow>, GatewayError> {
        self.inner.file_now(t, n, w, s, tells).await
    }
    async fn file_rights(
        &self,
        t: &Requester,
        n: NamespaceId,
        w: FileRef<'_>,
    ) -> Result<Option<(Rights, Option<View>)>, GatewayError> {
        self.inner.file_rights(t, n, w).await
    }
    async fn file_list(
        &self,
        t: &Requester,
        n: NamespaceId,
        w: FileRef<'_>,
    ) -> Result<Option<FileList>, GatewayError> {
        self.inner.file_list(t, n, w).await
    }
    async fn change_file_rights(
        &self,
        t: &Requester,
        n: NamespaceId,
        w: FileRef<'_>,
        new: NewRights,
        request: Option<[u8; 8]>,
    ) -> Result<RightsChange, GatewayError> {
        self.inner.change_file_rights(t, n, w, new, request).await
    }
    async fn list_directory(
        &self,
        t: &Requester,
        n: NamespaceId,
        d: Option<CompositionId>,
    ) -> Result<Option<Directory>, GatewayError> {
        self.inner.list_directory(t, n, d).await
    }
    async fn list_files(
        &self,
        t: &Requester,
        n: NamespaceId,
    ) -> Result<Vec<ListedFile>, GatewayError> {
        self.inner.list_files(t, n).await
    }
    async fn create_node(
        &self,
        t: &Requester,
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
        write_unanswered: AtomicBool::new(false),
        change_unanswered: AtomicBool::new(false),
        asked: Mutex::default(),
        held_up: Mutex::default(),
        refused: Mutex::default(),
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
    let files = NfsContext::new(
        NfsGateway::new(dynamic),
        Requester::unidentified(TENANT),
        NS,
    );
    m.server.files().insert(&files);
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

    // An "off" is told also without the tenant's keys, and anything else is not.
    let holds = InForce::default();
    let off = InForce {
        enabled: false,
        ..holds
    };
    let told = m.with_rules(Says(Ok(off), Ok(false))).policy().await;
    let told = told.unwrap();
    assert_eq!((told.enabled, told.whose), (false, vec![]));
    let refused = m.with_rules(Says(Ok(holds), Ok(true))).policy().await;
    assert!(refused.is_err());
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
    let (_, part) = m
        .read_version(f.clone(), (0, u64::MAX), None)
        .await
        .unwrap();
    assert_eq!(part.len(), 8 << 20, "hashed whole, so less at once");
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

/// The files of a node, as two people of the tenant have them.
fn files_of_two() -> ([NfsContext<Arc<Lossy>>; 2], Arc<Lossy>) {
    let [m, _] = servers();
    let (_, gw) = lossy(&m);
    let who = |subject: &str| {
        let identity = Identity {
            issuer: "https://idp".into(),
            subject: subject.into(),
            groups: Vec::new().into(),
        };
        Requester::identified(TENANT, identity)
    };
    let ann = NfsContext::new(NfsGateway::new(Arc::clone(&gw)), who("ann"), NS);
    let bob = ann.asked_by(who("bob"));
    ([ann, bob], gw)
}

/// ADR-059 D6: what one wrote is stored as theirs before another one's write goes
/// into the file, whoever has it stored in the end.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_write_stays_its_writers() {
    let ([ann, bob], gw) = files_of_two();
    let (fh, _) = ann.write_named("f", b"....".to_vec()).await.unwrap();
    gw.asked.lock().unwrap().clear();
    ann.buffer_write(&fh, 0, b"a").await.unwrap();
    ann.buffer_write(&fh, 1, b"a").await.unwrap();
    assert_eq!(gw.asked.lock().unwrap().len(), 0);
    bob.buffer_write(&fh, 2, b"b").await.unwrap();
    let asked = |who: &NfsContext<_>, data: &[u8]| (who.who().clone(), data.to_vec());
    assert_eq!(*gw.asked.lock().unwrap(), [asked(&ann, b"aa..")]);
    // A reader has it stored, and it is still a change of the one who wrote it.
    assert_eq!(ann.read(&fh, 0, 9).await.unwrap().data, b"aab.");
    // So is one that the other one asks to be stored.
    ann.buffer_write(&fh, 3, b"a").await.unwrap();
    bob.commit_writes(&fh).await.unwrap();
    // A stable write goes the same way.
    ann.buffer_write(&fh, 0, b"A").await.unwrap();
    bob.write_at(&fh, 1, b"B", 2).await.unwrap();
    let all = [
        asked(&ann, b"aa.."),
        asked(&bob, b"aab."),
        asked(&ann, b"aaba"),
        asked(&ann, b"Aaba"),
        asked(&bob, b"ABba"),
    ];
    assert_eq!(*gw.asked.lock().unwrap(), all);
}

/// Somebody lost the right to write. What they wrote is left out, and nothing of
/// anybody else goes with it. The verifier tells them.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_held_write_takes_nobody_elses_with_it() {
    let ([ann, bob], gw) = files_of_two();
    let (fh, _) = ann.write_named("f", b"....".to_vec()).await.unwrap();
    ann.buffer_write(&fh, 0, b"aaaa").await.unwrap();
    *gw.refused.lock().unwrap() = Some(ann.who().clone());
    bob.buffer_write(&fh, 1, b"b").await.unwrap();
    bob.commit_writes(&fh).await.unwrap();
    assert_eq!(bob.read(&fh, 0, 9).await.unwrap().data, b".b..");
}

/// While what somebody wrote is stored for another one's write, they write again.
/// That has to wait: the other one's write takes the place of what is held.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_during_the_hand_over_is_not_lost() {
    let ([ann, bob], gw) = files_of_two();
    let (fh, _) = ann.write_named("f", b"....".to_vec()).await.unwrap();
    ann.buffer_write(&fh, 0, b"a").await.unwrap();
    let (here, stored) = oneshot::channel();
    let (go_on, wait) = oneshot::channel();
    *gw.held_up.lock().unwrap() = Some((here, wait));
    let again = async {
        stored.await.unwrap();
        let write = ann.buffer_write(&fh, 1, b"a");
        let go_on = async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            go_on.send(()).unwrap();
        };
        tokio::join!(write, go_on).0
    };
    let (others, again) = tokio::join!(bob.buffer_write(&fh, 2, b"b"), again);
    others.unwrap();
    again.unwrap();
    assert_eq!(bob.read(&fh, 0, 9).await.unwrap().data, b"aab.");
}

/// The files of one server, and of another one over the same log, which no read of
/// the first knows of.
fn files_on_two_nodes() -> [NfsContext<Arc<dyn GatewayOps>>; 3] {
    let two = servers();
    let who = |subject: &str| {
        let identity = Identity {
            issuer: "https://idp".into(),
            subject: subject.into(),
            groups: Vec::new().into(),
        };
        Requester::identified(TENANT, identity)
    };
    let [here, there] = two.map(|m| {
        let gateway = Arc::clone(&m.gateway) as Arc<dyn GatewayOps>;
        NfsContext::new(NfsGateway::new(gateway), who("ann"), NS)
    });
    let bob = here.asked_by(who("bob"));
    let carol = there.asked_by(who("carol"));
    [here, bob, carol]
}

/// Somebody wrote and went away, and the file was stored on another node since.
/// Their old bytes are not laid over that when somebody else writes here.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_left_behind_does_not_undo_a_newer_one() {
    for stable in [0, 2] {
        let [ann, bob, carol] = files_on_two_nodes();
        let (fh, _) = ann.write_named("f", b"....".to_vec()).await.unwrap();
        let before = ann.write_verifier();
        ann.buffer_write(&fh, 0, b"a").await.unwrap();
        carol.write_at(&fh, 0, b"c", 2).await.unwrap();
        bob.write_at(&fh, 2, b"b", stable).await.unwrap();
        bob.commit_writes(&fh).await.unwrap();
        assert_eq!(carol.read(&fh, 0, 9).await.unwrap().data, b"c.b.");
        // Ann's client sends it again if it is still there.
        assert_ne!(ann.write_verifier(), before);
    }
}

/// The same when somebody else only asks for theirs to be stored.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_does_not_lay_somebody_elses_old_write_over_a_newer_one() {
    let [ann, bob, carol] = files_on_two_nodes();
    let (fh, _) = ann.write_named("f", b"....".to_vec()).await.unwrap();
    let before = ann.write_verifier();
    ann.buffer_write(&fh, 0, b"a").await.unwrap();
    carol.write_at(&fh, 0, b"c", 2).await.unwrap();
    bob.commit_writes(&fh).await.unwrap();
    assert_eq!(carol.read(&fh, 0, 9).await.unwrap().data, b"c...");
    assert_ne!(ann.write_verifier(), before);
}

/// Theirs is stored when somebody lost the right to write, so their COMMIT is
/// answered with success. Only the other one's is left out.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_does_not_answer_with_somebody_elses_refusal() {
    let ([ann, bob], gw) = files_of_two();
    let (fh, _) = ann.write_named("f", b"....".to_vec()).await.unwrap();
    bob.buffer_write(&fh, 1, b"b").await.unwrap();
    ann.buffer_write(&fh, 0, b"a").await.unwrap();
    *gw.refused.lock().unwrap() = Some(ann.who().clone());
    let before = ann.write_verifier();
    bob.commit_writes(&fh).await.unwrap();
    assert_ne!(ann.write_verifier(), before);
    assert_eq!(bob.read(&fh, 0, 9).await.unwrap().data, b".b..");
}

/// A cut is stored, and its answer is lost. It is sent again after somebody else
/// wrote, and does not take their bytes away, whether these are stored or not. The
/// next one does.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_cut_leaves_what_was_written_since() {
    for (stored, again) in [(false, false), (true, false), (false, true), (true, true)] {
        let ([ann, bob], gw) = files_of_two();
        let (fh, _) = ann.write_named("f", b"....".to_vec()).await.unwrap();
        gw.write_unanswered.store(true, SeqCst);
        let lost = ann.set_size(&fh, 0).await;
        assert!(matches!(lost, Err(GatewayError::ServiceUnavailable(_))));
        bob.buffer_write(&fh, 0, b"b").await.unwrap();
        if stored {
            bob.commit_writes(&fh).await.unwrap();
        }
        ann.set_size(&fh, 0).await.unwrap();
        if again {
            ann.set_size(&fh, 0).await.unwrap();
        }
        let left = if again { &b""[..] } else { b"b" };
        assert_eq!(bob.read(&fh, 0, 9).await.unwrap().data, left);
    }
}

/// The same if the server itself stored the cut, before anybody else wrote.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_cut_that_the_server_stored_is_not_made_twice() {
    let ([ann, bob], gw) = files_of_two();
    let (fh, _) = ann.write_named("f", b"....".to_vec()).await.unwrap();
    gw.write_unanswered.store(true, SeqCst);
    let lost = ann.set_size(&fh, 0).await;
    assert!(matches!(lost, Err(GatewayError::ServiceUnavailable(_))));
    bob.commit_writes(&fh).await.unwrap();
    bob.write_at(&fh, 0, b"b", 2).await.unwrap();
    ann.set_size(&fh, 0).await.unwrap();
    assert_eq!(bob.read(&fh, 0, 9).await.unwrap().data, b"b");
}

/// Two who write to one file at the same time wait for each other, and nothing of
/// either is lost.
#[tokio::test(flavor = "multi_thread")]
async fn two_writers_take_turns() {
    const EACH: usize = 50;
    let (two, _) = files_of_two();
    let (fh, _) = two[0].write_named("f", vec![b'.'; 2 * EACH]).await.unwrap();
    let turns = two.iter().zip([b"a", b"b"]).enumerate();
    let writes = turns.map(|(n, (files, byte))| async move {
        for i in 0..EACH {
            files
                .buffer_write(&fh, (2 * i + n) as u64, byte)
                .await
                .unwrap();
        }
    });
    let all = futures::future::join_all(writes);
    tokio::time::timeout(std::time::Duration::from_secs(30), all)
        .await
        .unwrap();
    let got = two[0].read(&fh, 0, 1000).await.unwrap().data;
    assert_eq!(got, b"ab".repeat(EACH));
}

/// A repeated removal is answered as before to the one who asked, and to nobody
/// else (ADR-059 D6).
#[tokio::test(flavor = "multi_thread")]
async fn a_change_without_an_answer_is_its_requesters() {
    let ([ann, bob], gw) = files_of_two();
    for (first, second) in [(&ann, &ann), (&ann, &bob)] {
        ann.write_named("f", b"x".to_vec()).await.unwrap();
        gw.change_unanswered.store(true, SeqCst);
        let lost = first.remove_file("f").await;
        assert!(matches!(lost, Err(GatewayError::ServiceUnavailable(_))));
        let again = second.remove_file("f").await;
        if first.who() == second.who() {
            again.unwrap();
        } else {
            assert!(matches!(again, Err(GatewayError::NotFound(_))), "{again:?}");
        }
    }
}

/// What a client that keeps content on its disk asks (ADR-031 §12 K2).
impl Mount {
    async fn ask_version(
        &self,
        node: Option<np::Node>,
        (offset, length): (u64, u64),
        version: Option<u64>,
        strict: bool,
    ) -> Answer<(np::ReadVersionResponse, Vec<u8>)> {
        let req = np::ReadVersionRequest {
            control: self.control(),
            namespace_id: ns(),
            node,
            offset,
            length,
            version,
            strict,
        };
        let (read, data): (np::ReadVersionResponse, _) =
            self.call("read_version", &req, &[]).await?;
        assert!(read.data.is_empty(), "the bytes come beside it");
        let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &data);
        assert_eq!(read.sha256, hash.as_ref());
        Ok((read, data))
    }

    async fn read_version(
        &self,
        node: Option<np::Node>,
        range: (u64, u64),
        version: Option<u64>,
    ) -> Answer<(np::ReadVersionResponse, Vec<u8>)> {
        self.ask_version(node, range, version, true).await
    }

    /// The version that an object read may see, and the size.
    async fn version_now(&self, node: Option<np::Node>) -> Answer<(Option<u64>, u64)> {
        let (now, data) = self.ask_version(node, (0, 0), None, false).await?;
        assert_eq!(data, b"");
        Ok((now.version, now.size))
    }
}

/// Content comes with its version, and none of a version that was not asked for.
#[tokio::test(flavor = "multi_thread")]
async fn content_comes_with_its_version() {
    let [here, there] = servers();
    let made = here.create(root(), "f", CreateMode::Open, 0).await.unwrap();
    let f = || made.node.clone();
    here.write(f(), 0, b"0123456789", true).await.unwrap();
    let first = there.getattr(f()).await.unwrap().version;
    assert_eq!(there.version_now(f()).await.unwrap(), (Some(first), 10));
    for wanted in [None, Some(first)] {
        let (read, data) = there.read_version(f(), (2, 3), wanted).await.unwrap();
        assert_eq!((read.version, read.size), (Some(first), 10));
        assert_eq!(data, b"234");
    }
    // The end of the file, and what is behind it.
    let (_, data) = there.read_version(f(), (8, 9), None).await.unwrap();
    assert_eq!(data, b"89");
    let (read, data) = there.read_version(f(), (10, 1), None).await.unwrap();
    assert_eq!((read.version, read.size, data), (Some(first), 10, vec![]));
    let (read, data) = there.read_version(f(), (0, 0), None).await.unwrap();
    assert_eq!((read.version, read.size, data), (Some(first), 10, vec![]));

    here.write(f(), 0, b"A", true).await.unwrap();
    let (read, data) = there.read_version(f(), (0, 9), Some(first)).await.unwrap();
    let second = read.version.expect("a version");
    assert_ne!(second, first);
    assert_eq!((read.size, data), (10, vec![]), "none of another version");
    let (read, data) = there.read_version(f(), (0, 2), Some(second)).await.unwrap();
    assert_eq!((read.version, data), (Some(second), b"A1".to_vec()));

    // Content that may be old is not given, since a client would keep it.
    is(there.ask_version(f(), (0, 1), None, false).await, "EINVAL");
    let dir = here.mkdir(root(), "dir").await.unwrap().node;
    assert!(there.read_version(dir, (0, 1), None).await.is_err());
}

/// What was written to this server and is not synced is part of a file. Who asks for content has it
/// stored first. Who only asks for the version is told that there is none.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_not_stored_has_no_version() {
    let [here, there] = servers();
    let made = here.create(root(), "f", CreateMode::Open, 0).await.unwrap();
    let f = || made.node.clone();
    here.write(f(), 0, b"old", true).await.unwrap();
    let old = here.getattr(f()).await.unwrap().version;
    here.write(f(), 0, b"new", false).await.unwrap();
    assert_eq!(here.version_now(f()).await.unwrap().0, None);
    assert_eq!(there.version_now(f()).await.unwrap(), (Some(old), 3));

    let (read, data) = here.read_version(f(), (0, 9), Some(old)).await.unwrap();
    assert_eq!(data, b"", "not the old one any more");
    let new = read.version.expect("it is stored now");
    assert_ne!(new, old);
    let (read, data) = there.read_version(f(), (0, 9), Some(new)).await.unwrap();
    assert_eq!((read.version, data), (Some(new), b"new".to_vec()));
    assert_eq!(here.version_now(f()).await.unwrap(), (Some(new), 3));
}

/// Somebody writes to the file at the same server all the time. Bytes that are asked for as part of a
/// version are of that version, or there are none.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_in_between_gives_no_bytes_of_another_version() {
    let [here, _] = servers();
    let made = here.create(root(), "f", CreateMode::Open, 0).await.unwrap();
    let f = || made.node.clone();
    here.write(f(), 0, b"old", true).await.unwrap();
    let old = here.getattr(f()).await.unwrap().version;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writes = {
        let (here, f, stop) = (here.clone(), f(), Arc::clone(&stop));
        tokio::spawn(async move {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                here.write(f.clone(), 0, b"new", false).await.unwrap();
                tokio::task::yield_now().await;
            }
        })
    };
    let mut without = 0;
    for _ in 0..300 {
        let asked = here.read_version(f(), (0, 9), Some(old)).await;
        // "Ask again" is an answer too.
        let Ok((read, data)) = asked else { continue };
        without += usize::from(read.version.is_none());
        if read.version != Some(old) {
            assert_eq!(data, b"", "{:?}", read.version);
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writes.await.unwrap();
    assert!(without > 0, "no write came in between");
}

/// What the control plane says, for these tests.
struct Says(Result<InForce, CannotTell>, Result<bool, CannotTell>);

#[async_trait::async_trait]
impl CacheRules for Says {
    async fn policy(&self, tenant: OrgId) -> Result<InForce, CannotTell> {
        assert_eq!(tenant, TENANT);
        self.0
    }

    async fn may_keep(&self, tenant: OrgId, namespace: NamespaceId) -> Result<bool, CannotTell> {
        assert_eq!((tenant, namespace), (TENANT, NS));
        self.1
    }
}

impl Mount {
    fn with_rules(&self, rules: Says) -> Self {
        let key = SystemMasterKey::new([0; 32], KeyEpoch(1));
        let signing = Arc::new(SigningKeys::new(&key, 60_000));
        let gateway = Arc::clone(&self.gateway) as Arc<dyn GatewayOps>;
        let server = ServerImpl::new(gateway, signing).with_cache_rules(Arc::new(rules));
        let server = Arc::new(server);
        Self {
            server,
            ..self.clone()
        }
    }

    async fn policy(&self) -> Answer<np::GetCachePolicyResponse> {
        let tenant = self.tenant.0.to_string();
        let req = np::GetCachePolicyRequest {
            tenant_id: Some(kiseki_proto::v1::OrgId { value: tenant }),
            namespace_id: ns(),
        };
        Ok(self.call("get_cache_policy", &req, &[]).await?.0)
    }
}

/// Each answer says whether it may be kept. A server that cannot tell does not say yes.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_is_told_what_it_may_keep() {
    let [plain, _] = servers();
    let made = plain.create(root(), "f", CreateMode::Open, 0).await;
    let f = made.unwrap().node;
    let holds = InForce {
        max_bytes: 7,
        ttl_ms: 8,
        ..InForce::default()
    };
    for (rule, told) in [
        (Ok(true), np::MayKeep::Yes),
        (Ok(false), np::MayKeep::No),
        (Err(CannotTell), np::MayKeep::Unspecified),
    ] {
        let m = plain.with_rules(Says(Ok(holds), rule));
        for strict in [true, false] {
            let read = m.ask_version(f.clone(), (0, 0), None, strict).await;
            assert_eq!(read.unwrap().0.may_keep(), told, "{strict}");
        }
        let policy = m.policy().await.unwrap();
        assert_eq!(policy.may_keep(), told);
        assert_eq!((policy.enabled, policy.staging), (true, false));
        assert_eq!((policy.max_bytes, policy.metadata_ttl_ms), (7, 8));
        assert_eq!(policy.modes, [kiseki_proto::v1::CacheMode::Organic as i32]);
        assert_eq!(policy.whose.len(), 16);
    }
    let unknown = plain.with_rules(Says(Err(CannotTell), Ok(true)));
    assert!(unknown.policy().await.is_err());
    // Nobody gave this one rules.
    assert!(plain.policy().await.is_err());
    let read = plain.read_version(f, (0, 0), None).await.unwrap().0;
    assert_eq!(read.may_keep(), np::MayKeep::Unspecified);

    let liar = Mount {
        cert: OTHER,
        ..plain.with_rules(Says(Ok(holds), Ok(true)))
    };
    let refused = liar.policy().await.unwrap_err();
    assert!(refused.contains("san_payload_tenant_mismatch"), "{refused}");
}

/// `I-Acc6`: a cache belongs to one identity, whichever server is asked.
#[tokio::test(flavor = "multi_thread")]
async fn each_identity_has_a_cache_of_its_own() {
    let [here, there] = servers();
    let by = |issuer: &str, subject: &str| Identity {
        issuer: issuer.into(),
        subject: subject.into(),
        groups: Groups::Known(Vec::new()),
    };
    let alice = || by("idp", "alice");
    let whose = async |who: Requester, certificate: &str| {
        let whose = here.gateway.cache_owner(&who, certificate).await.unwrap();
        let same = there.gateway.cache_owner(&who, certificate).await.unwrap();
        assert_eq!(whose, same);
        whose
    };
    let first = whose(Requester::identified(TENANT, alice()), "job-1").await;
    let again = Requester::identified(
        TENANT,
        Identity {
            groups: Groups::Known(vec!["staff".to_owned()]),
            ..alice()
        },
    );
    assert_eq!(whose(again, "job-2").await, first, "from another machine");

    let mut all = HashSet::from([first]);
    for (who, certificate) in [
        (Requester::identified(TENANT, by("idp", "bob")), "job-1"),
        (Requester::identified(TENANT, by("idpa", "lice")), "job-1"),
        (Requester::tenant_admin(TENANT, alice()), "job-1"),
        (Requester::unidentified(TENANT), "job-1"),
        (Requester::unidentified(TENANT), "job-2"),
        (Requester::unidentified(TENANT), "alice"),
    ] {
        assert!(all.insert(whose(who, certificate).await), "{certificate}");
    }
}
