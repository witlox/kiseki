//! A namespace whose names are spread over several shards. The shards have no
//! common order, so each node applies them in its own.
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // `apply` is for tests whose log is a spy
mod hydrate;

#[path = "common/lists.rs"]
mod lists;
#[path = "common/who.rs"]
mod who;
use kiseki_common::rights::{Requester, Source};
use who::unidentified;

use kiseki_chunk::store::ChunkStore;
use kiseki_chunk::{AsyncChunkOps, ReclaimFence};
use kiseki_common::ids::{CompositionId, NamespaceId, NodeId, OrgId, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::{CompositionOps as _, CompositionStore};
use kiseki_composition::hydrator::CompositionHydrator;
use kiseki_composition::look::Looked;
use kiseki_composition::naming::NameKeySource as _;
use kiseki_composition::node::{NameCondition, NamedChange, NodeCreate, NodeKind};
use kiseki_composition::rights::JudgedBy;
use kiseki_composition::HydratorRegistry;
use kiseki_control::shard_topology::{NamespaceShardMapStore, ShardTopologyConfig};
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::{
    ControlReadIndex, InMemoryGateway, ReplacedSweep, StalenessTerms,
};
use kiseki_gateway::ops::{
    GatewayOps as _, NextVersion, ReadRequest, ReadResponse, Sends, WriteRequest, WriteResponse,
    WriteSurface,
};
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::LogOps;
use kiseki_log::MemShardStore;

const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(1));
const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));
/// Every namespace's own shard. It has its policy and is in no map.
const HOME: ShardId = ShardId(uuid::Uuid::from_u128(1));

struct Cluster {
    log: Arc<MemShardStore>,
    map: Arc<NamespaceShardMapStore>,
    shards: Vec<ShardId>,
    chunks: Arc<dyn AsyncChunkOps>,
}

impl Cluster {
    fn new() -> Self {
        let map = Arc::new(NamespaceShardMapStore::new());
        let nodes = [1, 2, 3].map(NodeId);
        let config = ShardTopologyConfig::default();
        let ns = NS.0.to_string();
        map.create_namespace(&ns, TENANT, &config, &nodes, None)
            .unwrap();
        let log = Arc::new(MemShardStore::new());
        let ranges = map.get(&ns, TENANT).unwrap().shards;
        assert!(ranges.len() > 2);
        log.create_shard(HOME, TENANT, NodeId(1), ShardConfig::default());
        for r in &ranges {
            log.create_shard(r.shard_id, TENANT, NodeId(1), ShardConfig::default());
            log.update_shard_range(r.shard_id, r.range_start, r.range_end);
        }
        Self {
            log,
            map,
            shards: std::iter::once(HOME)
                .chain(ranges.iter().map(|r| r.shard_id))
                .collect(),
            chunks: kiseki_chunk::arc_async(ChunkStore::new()),
        }
    }

    /// A node that has applied nothing.
    fn node(&self) -> InMemoryGateway {
        let log = Arc::clone(&self.log) as Arc<dyn LogOps + Send + Sync>;
        let store = CompositionStore::new().with_log(log);
        store.add_namespace(kiseki_composition::namespace::Namespace {
            id: NS,
            tenant_id: TENANT,
            shard_id: HOME,
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),
            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });
        let key = SystemMasterKey::new([0; 32], KeyEpoch(1));
        let gw = InMemoryGateway::new(store, Arc::clone(&self.chunks), key)
            .with_tenant_keys(hydrate::tenant_keys());
        gw.set_shard_map(Arc::clone(&self.map), None);
        gw
    }

    /// A node that follows every shard.
    fn live(&self) -> InMemoryGateway {
        let gw = self.node();
        let log = Arc::clone(&self.log) as _;
        let hydrators = HydratorRegistry::new(gw.compositions_handle(), log, None)
            .with_name_keys(hydrate::tenant_keys());
        for shard in &self.shards {
            hydrators.register(*shard);
        }
        gw
    }

    /// What a node has that applies one shard after the other.
    async fn after<'a>(&self, shards: impl Iterator<Item = &'a ShardId>) -> Names {
        let gw = self.node();
        for shard in shards {
            let mut hydrator = CompositionHydrator::new(gw.compositions_handle(), *shard)
                .with_name_keys(hydrate::tenant_keys());
            while hydrator.poll(self.log.as_ref()).await > 0 {}
        }
        names(&gw).await
    }

    /// Two names in one shard, and one in another.
    async fn three_names(&self, gw: &InMemoryGateway) -> [String; 3] {
        let mut by_shard: std::collections::HashMap<ShardId, Vec<String>> =
            std::collections::HashMap::new();
        for n in 0..40 {
            let name = format!("probe-{n}");
            let id = put(gw, &name).await;
            by_shard.entry(shard_of(gw, id)).or_default().push(name);
        }
        let (home, mut two) = by_shard
            .clone()
            .into_iter()
            .find(|(_, n)| n.len() > 1)
            .unwrap();
        let other = by_shard
            .into_iter()
            .find(|(shard, _)| *shard != home)
            .unwrap();
        [two.remove(0), two.remove(0), other.1[0].clone()]
    }
}

/// @lemma I-Acc3. ADR-059 D7: a change says up to where each other shard was seen that
/// had a say in it, so that no node shows it before it has as much. For a file these
/// are the shards of the directories above it. A directory has a say in all that is
/// below it, which can be in any shard.
#[tokio::test]
async fn a_change_says_what_it_was_judged_by() {
    use kiseki_common::rights::{Entry, Right, Rights, Who};
    let cluster = Cluster::new();
    let gw = Arc::new(cluster.live());
    let anyone = Entry {
        rights: Rights::ALL,
        ..lists::entry(Who::Anyone, Right::Read, lists::ALL_OF_IT)
    };
    gw.set_rights_source(lists::Kept::stored(vec![anyone]) as _);
    let nfs = kiseki_gateway::nfs_ops::NfsContext::new(
        kiseki_gateway::nfs::NfsGateway::new(Arc::clone(&gw)),
        Requester::unidentified(TENANT),
        NS,
    );
    let key = hydrate::tenant_keys().name_key(TENANT).await.unwrap();
    let store = gw.compositions_handle();
    let judged_by = |name: &str| {
        let none = JudgedBy::default();
        let look = store.look(NS, name, &none, &cluster.shards, key.as_ref());
        let Looked::All(look) = look.unwrap() else {
            panic!("{name} is not all there")
        };
        let there = look.there.unwrap();
        (there.object.id, there.object.node.judged_by.clone())
    };
    let shards = |by: &JudgedBy| by.positions().iter().map(|(s, _)| *s).collect::<Vec<_>>();

    nfs.mkdir("d").await.unwrap();
    let (d, by) = judged_by("d");
    let mut all = cluster.shards.clone();
    all.sort_by_key(|s| s.0);
    assert_eq!(shards(&by), all);
    let above = shard_of(&gw, d);

    // Objects, however they are sent.
    let mut shards_of_objects = std::collections::HashSet::new();
    for n in 0..40 {
        let name = format!("d/object-{n}");
        let id = if n % 2 == 0 {
            put(&gw, &name).await
        } else {
            let whom = Requester::unidentified(TENANT);
            let upload = gw.start_multipart(&whom, NS, &name).await.unwrap();
            gw.upload_part(&upload, 1, b"part").await.unwrap();
            gw.complete_multipart(&upload, Some(&name)).await.unwrap()
        };
        nfs.lookup_by_name(&name).await.unwrap().unwrap();
        let (stored, by) = judged_by(&name);
        assert_eq!((stored, shards(&by)), (id, vec![above]), "{name}");
        shards_of_objects.insert((n % 2, shard_of(&gw, id)));
        if shards_of_objects.len() > 3 {
            break;
        }
    }
    assert!(shards_of_objects.len() > 3, "all in one shard");

    // Each file, whatever shard it is in itself.
    let mut elsewhere = None;
    for n in 0..40 {
        let name = format!("d/{n}");
        let make = NodeCreate {
            kind: NodeKind::File,
            ..NodeCreate::default()
        };
        let whom = Requester::unidentified(TENANT);
        gw.create_node(&whom, NS, &name, make).await.unwrap();
        let (id, by) = judged_by(&name);
        assert_eq!(shards(&by), [above], "{name}");
        if shard_of(&gw, id) != above {
            elsewhere = Some(name);
            break;
        }
    }
    let name = elsewhere.unwrap();

    // New content is judged by what is there then.
    let (fh, _) = nfs.lookup_by_name(&name).await.unwrap().unwrap();
    nfs.mkdir("d/sub").await.unwrap();
    let mut n = 0;
    let now = loop {
        let id = put(&gw, &format!("more-{n}")).await;
        if shard_of(&gw, id) == above {
            break store.applied(above).unwrap();
        }
        n += 1;
    };
    nfs.write_at(&fh, 0, b"new", 2).await.unwrap();
    // Which waits until this node has it.
    assert_eq!(nfs.getattr(&fh).await.unwrap().size, 3);
    let (_, written) = judged_by(&name);
    assert_eq!(shards(&written), [above]);
    assert!(written.positions()[0].1 >= now, "{written:?} {now:?}");

    // At a new place it is judged by what is above that place as well.
    let (sub, _) = judged_by("d/sub");
    let both = [above, shard_of(&gw, sub)];
    let mut moved = false;
    for n in 0..200 {
        let to = format!("d/sub/{n}");
        match nfs.rename_file(&name, &to).await {
            // It would be in another shard.
            Err(GatewayError::CrossShardRename) => continue,
            answer => answer.unwrap(),
        }
        nfs.lookup_by_name(&to).await.unwrap().unwrap();
        let (_, by) = judged_by(&to);
        assert!(both.iter().all(|s| shards(&by).contains(s)), "{by:?}");
        moved = true;
        break;
    }
    assert!(moved);
}

/// Every name with its object and file.
type Names = Vec<(String, CompositionId, CompositionId)>;

async fn names(gw: &InMemoryGateway) -> Names {
    let files = gw.list_files(unidentified(TENANT), NS).await.unwrap();
    let mut names: Names = files
        .into_iter()
        .map(|f| (f.name, f.object, f.file))
        .collect();
    names.sort_by(|a, b| a.0.cmp(&b.0));
    names
}

fn shard_of(gw: &InMemoryGateway, id: CompositionId) -> ShardId {
    gw.shard_of(&gw.compositions_handle().get(id).unwrap())
        .unwrap()
}

fn write(name: Option<&str>, surface: WriteSurface) -> WriteRequest {
    WriteRequest {
        who: Requester::unidentified(TENANT),
        namespace_id: NS,
        data: b"data".to_vec(),
        name: name.map(str::to_owned),
        conditional: None,
        workflow_ref: None,
        idempotency_key: None,
        comp_id_override: None,
        tier: None,
        surface,
        continues: None,
        content_type: None,
    }
}

/// An S3 PUT that this node has applied.
async fn put(gw: &InMemoryGateway, name: &str) -> CompositionId {
    let put = gw.write(write(Some(name), WriteSurface::S3)).await.unwrap();
    for _ in 0..500 {
        if gw.compositions_handle().get(put.composition_id).is_ok() {
            return put.composition_id;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("never applied");
}

fn change(id: u128, file: CompositionId, name: &str, to: Option<&str>) -> NamedChange {
    NamedChange {
        id: uuid::Uuid::from_u128(id),
        namespace_id: NS,
        file,
        name: name.into(),
        to: to.map(str::to_owned),
    }
}

/// @lemma I-V2. What happened to a name is in one shard, so every node has the
/// same names whatever order it applies the shards in. Before, a Create went by
/// its object's id: a node that met the first of two after the Delete of the
/// second had the deleted name for good.
#[tokio::test(flavor = "multi_thread")]
async fn nodes_agree_in_whatever_order_they_apply_the_shards() {
    let cluster = Cluster::new();
    let gw = cluster.live();
    let key = |n: u32, what: &str| format!("{what}-{n}");
    for n in 0..12 {
        // Replaced, then deleted.
        put(&gw, &key(n, "gone")).await;
        let last = put(&gw, &key(n, "gone")).await;
        gw.delete(unidentified(TENANT), NS, last).await.unwrap();
        // Replaced, and what was replaced deleted by its id.
        let first = put(&gw, &key(n, "kept")).await;
        put(&gw, &key(n, "kept")).await;
        gw.delete(unidentified(TENANT), NS, first).await.unwrap();
    }
    let here = names(&gw).await;
    assert_eq!(here.len(), 12);
    let up = cluster.after(cluster.shards.iter()).await;
    let down = cluster.after(cluster.shards.iter().rev()).await;
    assert_eq!(up, here);
    assert_eq!(down, here);
}

/// @lemma I-V2. The same for objects: none that was deleted by its id comes back with a Create that a node applies later.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_object_stays_deleted_on_every_node() {
    let cluster = Cluster::new();
    let gw = cluster.live();
    let mut gone = Vec::new();
    for n in 0..12 {
        let replaced = put(&gw, &format!("k{n}")).await;
        put(&gw, &format!("k{n}")).await;
        gw.delete(unidentified(TENANT), NS, replaced).await.unwrap();
        gone.push(replaced);
    }
    let late = cluster.node();
    for shard in cluster.shards.iter().rev() {
        let mut hydrator = CompositionHydrator::new(late.compositions_handle(), *shard)
            .with_name_keys(hydrate::tenant_keys());
        while hydrator.poll(cluster.log.as_ref()).await > 0 {}
    }
    for id in gone {
        assert!(late.compositions_handle().get(id).is_err());
    }
}

/// I-L5: an object that was moved into a slab leaves its bytes where they are.
/// Another object can have the same ones, and nobody has read them back from
/// the slab. Before, every node released its copy: this object was gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_into_a_slab_frees_nothing() {
    let cluster = Cluster::new();
    let gw = cluster.live();
    let moved = put(&gw, "moved").await;
    let row = gw.compositions_handle().get(moved).unwrap();
    let slab = kiseki_common::SlabId(uuid::Uuid::from_u128(3));
    kiseki_composition::log_bridge::emit_migrate_chunk_locations(
        cluster.log.as_ref(),
        shard_of(&gw, moved),
        TENANT,
        moved,
        row.hashed_key,
        "hot",
        slab,
        &[(0, 0, 4)],
    )
    .await
    .unwrap();
    let is_cold = || {
        let row = gw.compositions_handle().get(moved).unwrap();
        matches!(
            row.location_for(0),
            kiseki_common::ChunkRefLocation::Cold { .. }
        )
    };
    while !is_cold() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // Time for a release that would come after; then what each node does every
    // minute.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    cluster.chunks.gc().await;
    let chunk = row.chunks[0].chunk_id;
    let held = cluster.chunks.read_chunk(&chunk, None).await;
    assert!(held.is_ok(), "the object's bytes: {held:?}");
    let read = gw.read(ReadRequest {
        who: Requester::unidentified(TENANT),
        namespace_id: NS,
        composition_id: moved,
        offset: 0,
        length: u64::MAX,
        surface: kiseki_gateway::ops::ReadSurface::Object,
    });
    assert_eq!(read.await.unwrap().data, b"data");
}

/// I-L8: a rename needs both names in one shard. A file keeps its identity in
/// a namespace with several, and a directory can be made there.
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_is_refused_only_across_shards() {
    let cluster = Cluster::new();
    let gw = cluster.live();
    let [from, near, far] = cluster.three_names(&gw).await;
    let file = put(&gw, "f").await;
    let dir = NodeCreate {
        kind: NodeKind::Directory,
        condition: NameCondition::Absent,
        ..NodeCreate::default()
    };
    gw.create_node(unidentified(TENANT), NS, "d", dir)
        .await
        .unwrap();

    // What NFS creates is where a PUT of the same name would be.
    for n in 0..8 {
        let (name, node) = (format!("n{n}"), NodeCreate::default());
        gw.create_node(unidentified(TENANT), NS, &name, node)
            .await
            .unwrap();
        let made = names(&gw).await.into_iter().find(|n| n.0 == name).unwrap();
        let shard = shard_of(&gw, made.1);
        assert_eq!(shard, shard_of(&gw, put(&gw, &name).await), "{name}");
    }

    let there = names(&gw).await;
    let file_of = |names: &Names, name: &str| names.iter().find(|n| n.0 == name).map(|n| n.2);
    let moved = file_of(&there, &from).unwrap();
    let refused = gw
        .change_name(
            unidentified(TENANT),
            change(1, moved, &from, Some(&far)),
            &Sends::default(),
        )
        .await;
    assert!(matches!(refused, Err(GatewayError::CrossShardRename)));
    gw.change_name(
        unidentified(TENANT),
        change(2, moved, &from, Some(&near)),
        &Sends::default(),
    )
    .await
    .unwrap();

    // The next version of a file is in the file's shard, whatever its id says.
    let mut flushed = moved;
    for n in 0..8 {
        let mut flush = write(None, WriteSurface::Nfs);
        flush.continues = Some(NextVersion {
            file: moved,
            from: flushed,
            sends: Sends::default(),
        });
        flush.data = vec![n; 4];
        let before = shard_of(&gw, flushed);
        flushed = gw.write(flush).await.unwrap().composition_id;
        names(&gw).await;
        assert_eq!(shard_of(&gw, flushed), before);
    }
    gw.change_name(
        unidentified(TENANT),
        change(3, file, "f", None),
        &Sends::default(),
    )
    .await
    .unwrap();

    let here = names(&gw).await;
    assert_eq!(file_of(&here, &from), None);
    assert_eq!(file_of(&here, "f"), None);
    assert!(here.contains(&(near, flushed, moved)));
    let down = cluster.after(cluster.shards.iter().rev()).await;
    assert_eq!(down, here);
}

/// @lemma I-V2. A node can have a namespace before its shard map. It refuses
/// what it cannot route: before, it stored it in the namespace's own shard,
/// which has no order with the shard that the name belongs to.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_without_the_map_takes_no_write() {
    let cluster = Cluster::new();
    let ready = cluster.live();
    let file = put(&ready, "f").await;
    let no_maps = || Arc::new(NamespaceShardMapStore::new());
    let gw = cluster.live();
    names(&gw).await;
    gw.set_shard_map(no_maps(), Some(NamespaceId(uuid::Uuid::from_u128(2))));

    let refused = |answer: Result<(), GatewayError>| {
        assert!(
            matches!(answer, Err(GatewayError::ServiceUnavailable(_))),
            "{answer:?}"
        );
    };
    let put_f = gw.write(write(Some("f"), WriteSurface::S3)).await;
    refused(put_f.map(|_| ()));
    refused(gw.delete(unidentified(TENANT), NS, file).await);
    refused(
        gw.change_name(
            unidentified(TENANT),
            change(1, file, "f", None),
            &Sends::default(),
        )
        .await,
    );
    let made = gw
        .create_node(unidentified(TENANT), NS, "d", NodeCreate::default())
        .await;
    refused(made.map(|_| ()));
    assert!(gw
        .shard_of(&gw.compositions_handle().get(file).unwrap())
        .is_err());

    // The namespace that has no map by design has its own shard.
    gw.set_shard_map(no_maps(), Some(NS));
    let stored = put(&gw, "g").await;
    assert_eq!(shard_of(&gw, stored), HOME);
}

/// @lemma I-V2. A multipart completion is in its name's shard. One that is
/// tried again makes the same object, so it cannot have another name: a first
/// try that got into the log would be in the shard of the first name.
#[tokio::test(flavor = "multi_thread")]
async fn a_completion_is_in_the_shard_of_its_one_name() {
    let cluster = Cluster::new();
    let gw = cluster.live();
    let [name, _, other] = cluster.three_names(&gw).await;
    let upload = gw
        .start_multipart(unidentified(TENANT), NS, &name)
        .await
        .unwrap();
    gw.upload_part(&upload, 1, b"data").await.unwrap();
    let wrong = gw.complete_multipart(&upload, Some(&other)).await;
    assert!(matches!(wrong, Err(GatewayError::NotFound(_))), "{wrong:?}");
    let default = Some(NamespaceId(uuid::Uuid::from_u128(2)));
    gw.set_shard_map(Arc::new(NamespaceShardMapStore::new()), default);
    let refused = gw.complete_multipart(&upload, Some(&name)).await;
    assert!(
        matches!(refused, Err(GatewayError::ServiceUnavailable(_))),
        "{refused:?}"
    );

    gw.set_shard_map(Arc::clone(&cluster.map), default);
    let wrong = gw.complete_multipart(&upload, Some(&other)).await;
    assert!(matches!(wrong, Err(GatewayError::NotFound(_))), "{wrong:?}");
    let made = gw.complete_multipart(&upload, Some(&name)).await.unwrap();
    let named = put(&gw, &name).await;
    assert_eq!(shard_of(&gw, made), shard_of(&gw, named));
    assert!(names(&gw).await.iter().any(|n| n.1 == named));

    // An object's own id would lead to that shard now and then.
    for _ in 0..10 {
        let upload = gw
            .start_multipart(unidentified(TENANT), NS, &name)
            .await
            .unwrap();
        gw.upload_part(&upload, 1, b"data").await.unwrap();
        let made = gw.complete_multipart(&upload, Some(&name)).await.unwrap();
        assert!(names(&gw).await.iter().any(|n| n.1 == made));
        assert_eq!(shard_of(&gw, made), shard_of(&gw, named));
    }
}

/// One file that a flush replaces right after its name was looked up: the
/// object found first is gone, and the file was there all the time.
struct ReplacedMeanwhile(std::sync::atomic::AtomicU32);

#[async_trait::async_trait]
impl kiseki_gateway::ops::GatewayOps for ReplacedMeanwhile {
    async fn lookup_object_by_name(
        &self,
        _who: &Requester,
        _: NamespaceId,
        name: &str,
    ) -> Result<Option<CompositionId>, GatewayError> {
        let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // The object of `gone` was deleted and its name stays: no retry helps.
        let n = if name == "gone" { 0 } else { n.min(1) };
        Ok(Some(CompositionId(uuid::Uuid::from_u128(n.into()))))
    }
    async fn read(&self, req: ReadRequest) -> Result<ReadResponse, GatewayError> {
        if req.composition_id.0.is_nil() {
            return Err(GatewayError::NotFound("replaced".into()));
        }
        Ok(ReadResponse {
            data: b"new".to_vec(),
            eof: true,
            content_type: None,
            written_ms: None,
        })
    }
    async fn write(&self, _: WriteRequest) -> Result<WriteResponse, GatewayError> {
        unreachable!()
    }
    async fn delete(
        &self,
        _who: &Requester,
        _: NamespaceId,
        _: CompositionId,
    ) -> Result<(), GatewayError> {
        unreachable!()
    }
}

/// Clause (R). S3 and native answer a read by name with the object that has
/// the name now, and its `ETag`.
#[tokio::test]
async fn a_read_by_name_follows_a_replacement() {
    use axum::http::Request;
    use tower::ServiceExt as _;
    let gw = || ReplacedMeanwhile(std::sync::atomic::AtomicU32::new(0));
    let now = uuid::Uuid::from_u128(1).to_string();
    for (method, key, status) in [
        ("GET", "f", 200),
        ("HEAD", "f", 200),
        ("GET", "gone", 404),
        ("HEAD", "gone", 404),
    ] {
        let s3 = kiseki_gateway::s3::S3Gateway::new(gw());
        let app = kiseki_gateway::s3_server::s3_router(s3, TENANT);
        let request = Request::builder().method(method).uri(format!("/b/{key}"));
        let request = request.body(axum::body::Body::empty()).unwrap();
        let answer = app.oneshot(request).await.unwrap();
        assert_eq!(answer.status(), status, "{method} {key}");
        if status == 200 {
            assert_eq!(answer.headers()["etag"], format!("\"{now}\""));
        }
    }
}

/// The same for the native verbs.
#[tokio::test]
async fn a_native_read_by_name_follows_a_replacement() {
    use kiseki_gateway::native::{tcp_framed::TcpFramedPrincipal, ServerImpl, SigningKeys};
    use kiseki_gateway::ops::ReadSurface;
    use kiseki_proto::v1::native::{self as np, get_object_request, head_object_request};
    let keys = || {
        Arc::new(SigningKeys::new(
            &SystemMasterKey::new([1; 32], KeyEpoch(1)),
            60_000,
        ))
    };
    let server = || {
        let gw = ReplacedMeanwhile(std::sync::atomic::AtomicU32::new(0));
        ServerImpl::new(Arc::new(gw), keys())
    };
    let who = TcpFramedPrincipal::new("", kiseki_proto::native_contract::ConnectionId(0));
    let control = || {
        Some(np::ControlFields {
            tenant_id: Some(kiseki_proto::v1::OrgId {
                value: TENANT.0.to_string(),
            }),
            idempotency_key: vec![1; 16],
            workflow_ref: String::new(),
            cache_hint: None,
            conditional: None,
        })
    };
    let namespace_id = || {
        Some(kiseki_proto::v1::NamespaceId {
            value: NS.0.to_string(),
        })
    };
    for (name, there) in [("f", true), ("gone", false)] {
        let get = np::GetObjectRequest {
            control: control(),
            namespace_id: namespace_id(),
            key: Some(get_object_request::Key::Name(name.into())),
            ..Default::default()
        };
        let got = server().get_object_as(&who, get, ReadSurface::Object).await;
        assert_eq!(got.is_ok_and(|got| got.data == b"new"), there, "GET {name}");
        let head = np::HeadObjectRequest {
            control: control(),
            namespace_id: namespace_id(),
            key: Some(head_object_request::Key::Name(name.into())),
        };
        assert_eq!(server().head_object(&who, head).await.is_ok(), there);
    }
}

/// I-NG4 (I-L8): the native verb says so with its reason, and a name in the
/// same shard is taken.
#[tokio::test(flavor = "multi_thread")]
async fn the_native_rename_says_exdev() {
    use kiseki_gateway::native::tcp_framed::TcpFramedPrincipal;
    use kiseki_gateway::native::{ServerImpl, SigningKeys};
    use kiseki_proto::v1::native as np;

    let cluster = Cluster::new();
    let gw = Arc::new(cluster.live());
    let [from, near, far] = cluster.three_names(&gw).await;
    let key = SystemMasterKey::new([0; 32], KeyEpoch(1));
    let keys = Arc::new(SigningKeys::new(&key, 60_000));
    let server = ServerImpl::new(Arc::clone(&gw) as _, keys);
    let san = format!("spiffe://kiseki/tenant/{}", TENANT.0);
    let by = TcpFramedPrincipal::new(san.as_str(), kiseki_proto::native_contract::ConnectionId(1));
    let root = np::Node {
        kind: np::NodeKind::Root.into(),
        id: vec![],
    };
    let rename = |to: &str| np::RenameRequest {
        control: Some(np::ControlFields {
            tenant_id: Some(kiseki_proto::v1::OrgId {
                value: TENANT.0.to_string(),
            }),
            idempotency_key: vec![1; 8],
            ..Default::default()
        }),
        namespace_id: Some(kiseki_proto::v1::NamespaceId {
            value: NS.0.to_string(),
        }),
        src_parent: Some(root.clone()),
        src_name: from.clone(),
        dst_parent: Some(root.clone()),
        dst_name: to.into(),
    };
    let refused = server.rename_within_shard(&by, rename(&far)).await;
    let refused = refused.unwrap_err();
    assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
    assert_eq!(refused.message(), "EXDEV");
    let there = names(&gw).await;
    assert!(there.iter().any(|n| n.0 == from));
    let done = server.rename_within_shard(&by, rename(&near)).await;
    done.unwrap();
    let there = names(&gw).await;
    assert!(there.iter().all(|n| n.0 != from));
}

async fn read(gw: &InMemoryGateway, id: CompositionId) -> Result<ReadResponse, GatewayError> {
    gw.read(ReadRequest {
        who: Requester::unidentified(TENANT),
        namespace_id: NS,
        composition_id: id,
        offset: 0,
        length: u64::MAX,
        surface: kiseki_gateway::ops::ReadSurface::Object,
    })
    .await
}

async fn directory_and_link(gw: &Arc<InMemoryGateway>) {
    let nfs = kiseki_gateway::nfs::NfsGateway::new(Arc::clone(gw));
    let nfs = kiseki_gateway::nfs_ops::NfsContext::new(nfs, Requester::unidentified(TENANT), NS);
    nfs.mkdir("d").await.unwrap();
    nfs.symlink("l", "elsewhere").await.unwrap();
}

/// The tenant's admin, by the certificate.
fn admin(tenant: OrgId) -> &'static Requester {
    let identity = kiseki_common::rights::Identity {
        issuer: "certificate".into(),
        subject: "the-admin".into(),
        groups: vec![].into(),
    };
    Box::leak(Box::new(Requester::tenant_admin(tenant, identity)))
}

async fn unnamed(gw: &InMemoryGateway) -> Vec<CompositionId> {
    let listed = gw
        .unnamed_objects(admin(TENANT), NS, None, 99)
        .await
        .unwrap();
    listed.into_iter().map(|object| object.id).collect()
}

/// ADR-059 D1. What no name leads to is listed on every node: what never had
/// one, and what was replaced. It is looked at after everything that was
/// acknowledged, so a name that another node has just given counts.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_lists_what_no_name_leads_to() {
    let cluster = Cluster::new();
    let (a, b) = (cluster.live(), cluster.live());
    let a = Arc::new(a);
    directory_and_link(&a).await;
    let mut want = Vec::new();
    for n in 0..12 {
        want.push(put(&a, &format!("k{n}")).await);
        put(&a, &format!("k{n}")).await;
    }
    want.sort_unstable_by_key(|id| id.0);
    assert_eq!(unnamed(&b).await, want);

    let first = b.unnamed_objects(admin(TENANT), NS, None, 5).await.unwrap();
    assert_eq!(first.len(), 5);
    assert!(
        first.iter().all(|o| o.size == 4 && o.written_ms > 0),
        "{first:?}"
    );
    let rest = b
        .unnamed_objects(admin(TENANT), NS, Some(first[4].id), 99)
        .await;
    let rest = rest.unwrap();
    let ids: Vec<_> = first.iter().chain(&rest).map(|object| object.id).collect();
    assert_eq!(ids, want);

    let stranger = OrgId(uuid::Uuid::from_u128(8));
    let refused = b.unnamed_objects(admin(stranger), NS, None, 99).await;
    assert!(
        matches!(refused, Err(GatewayError::NamespaceNotFound(_))),
        "{refused:?}"
    );
}

const KEEP: Duration = Duration::from_secs(300);

/// A control plane that knows whether HIPAA applies, and nothing else. Without an answer to the
/// question what holds now, it is not known.
struct Tagged(AtomicBool, AtomicBool);

#[async_trait::async_trait]
impl ControlReadIndex for Tagged {
    async fn read_index(&self) -> Result<u64, String> {
        let answers = self.1.load(Ordering::SeqCst);
        answers.then_some(0).ok_or_else(|| "no leader".to_owned())
    }
    fn applied_index(&self) -> u64 {
        0
    }
    async fn staleness_terms(&self, _: NamespaceId, _: OrgId) -> StalenessTerms {
        StalenessTerms {
            has_hipaa: self.0.load(Ordering::SeqCst),
            ..StalenessTerms::default()
        }
    }
}

/// HIPAA applies at each of these nodes until it is said otherwise.
fn tag(nodes: &[&InMemoryGateway]) -> Arc<Tagged> {
    let tagged = Arc::new(Tagged(AtomicBool::new(true), AtomicBool::new(true)));
    for node in nodes {
        node.set_control_read_index(Arc::clone(&tagged) as _);
    }
    tagged
}

/// When `id` was over, by its row. `None`: it is not.
fn ended_ms(gw: &InMemoryGateway, id: CompositionId) -> Option<u64> {
    let row = gw.compositions_handle().get(id).unwrap();
    row.node.replaced_by.map(|_| row.node.ended_ms)
}

/// As [`ended_ms`], once this node has applied it.
async fn over_since(gw: &InMemoryGateway, id: CompositionId) -> u64 {
    for _ in 0..500 {
        if let Some(ms) = ended_ms(gw, id) {
            return ms;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("it is not over");
}

/// How a tenant ends an object that it stored as `k`. Returns whose name that was.
async fn end(gw: &InMemoryGateway, how: usize) -> CompositionId {
    let id = put(gw, "k").await;
    end_it(gw, how, id).await;
    id
}

/// How a tenant ends `id`, which has the name `k`.
async fn end_it(gw: &InMemoryGateway, how: usize, id: CompositionId) {
    let who = unidentified(TENANT);
    match how {
        0 => gw.delete(who, NS, id).await.unwrap(),
        1 => assert!(gw.delete_by_name(who, NS, "k").await.unwrap()),
        2 => {
            let change = NamedChange {
                id: uuid::Uuid::new_v4(),
                ..change(0, id, "k", None)
            };
            gw.change_name(who, change, &Sends::default())
                .await
                .unwrap();
        }
        3 => {
            put(gw, "k").await;
        }
        _ => {
            let upload = gw.start_multipart(who, NS, "k").await.unwrap();
            gw.upload_part(&upload, 1, b"more").await.unwrap();
            gw.complete_multipart(&upload, Some("k")).await.unwrap();
        }
    }
}

/// What the nodes' clocks say together: so much later than this one's, in milliseconds.
/// `None`: the others were not heard.
fn cluster_clock(nodes: &[&InMemoryGateway]) -> Arc<Mutex<Option<u64>>> {
    let later = Arc::new(Mutex::new(Some(0)));
    for node in nodes {
        let later = Arc::clone(&later);
        let clock = move || (*later.lock().unwrap()).map(|later| now_ms() + later);
        node.set_cluster_clock(Arc::new(clock));
    }
    later
}

const HOUR_MS: u64 = 3_600_000;

/// T5. What is ended is over since it was, and not since it was written. It is the time of the
/// nodes together that counts, so a node whose clock is hours behind says it right.
#[tokio::test(flavor = "multi_thread")]
async fn it_is_over_since_the_time_of_the_cluster_when_it_was_ended() {
    for how in 0..5 {
        let cluster = Cluster::new();
        let (a, b) = (cluster.live(), cluster.live());
        tag(&[&a, &b]);
        let later = cluster_clock(&[&a]);
        let id = put(&a, "k").await;
        *later.lock().unwrap() = Some(HOUR_MS);
        let from = now_ms() + HOUR_MS;
        end_it(&a, how, id).await;
        let until = now_ms() + HOUR_MS;
        let ended = over_since(&a, id).await;
        assert!((from..=until).contains(&ended), "{how}: {ended} {from}");
        assert_eq!(over_since(&b, id).await, ended, "{how}");
    }
}

/// T5, for a file that loses its name to one that is renamed.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_another_is_renamed_over_is_over_since_then() {
    let cluster = Cluster::new();
    let gw = cluster.live();
    tag(&[&gw]);
    let later = cluster_clock(&[&gw]);
    let [from, to, _] = cluster.three_names(&gw).await;
    let there = names(&gw).await;
    let named = |name: &str| there.iter().find(|n| n.0 == name).unwrap();
    let (moved, over) = (named(&from), named(&to).1);
    *later.lock().unwrap() = Some(HOUR_MS);
    let before = now_ms() + HOUR_MS;
    let renamed = change(7, moved.2, &from, Some(&to));
    gw.change_name(unidentified(TENANT), renamed, &Sends::default())
        .await
        .unwrap();
    let ended = ended_ms(&gw, over).expect("it is over");
    assert!((before..=now_ms() + HOUR_MS).contains(&ended));
    assert_eq!(ended_ms(&gw, moved.1), None);
}

/// T5: a node that has not heard the others' clocks ends nothing where HIPAA applies, as it could
/// say a time of long ago. Elsewhere it goes on.
#[tokio::test(flavor = "multi_thread")]
async fn without_the_time_of_the_cluster_nothing_is_ended_where_hipaa_applies() {
    let cluster = Cluster::new();
    let gw = cluster.live();
    let tagged = tag(&[&gw]);
    let later = cluster_clock(&[&gw]);
    let id = put(&gw, "k").await;
    *later.lock().unwrap() = None;
    let who = unidentified(TENANT);
    let gone = change(8, id, "k", None);
    let refused = [
        gw.delete(who, NS, id).await.err(),
        gw.change_name(who, gone, &Sends::default()).await.err(),
        gw.write(write(Some("k"), WriteSurface::S3)).await.err(),
    ];
    for (i, error) in refused.into_iter().enumerate() {
        let error = error.expect("refused");
        assert!(
            matches!(&error, GatewayError::ServiceUnavailable(why) if why.contains("HIPAA")),
            "{i}: {error:?}"
        );
    }
    assert_eq!(ended_ms(&gw, id), None);
    assert_eq!(names(&gw).await[0].1, id);
    tagged.0.store(false, Ordering::SeqCst);
    end_it(&gw, 3, id).await;
}

/// T1, T3: an object that never had a name has not ended. Its admin ends it, and hears until when
/// it stays; then its removal is refused like that of any other.
#[tokio::test(flavor = "multi_thread")]
async fn what_never_had_a_name_stays_too_once_the_admin_removes_it() {
    let cluster = Cluster::new();
    let gw = cluster.live();
    let tagged = tag(&[&gw]);
    let id = replaced(&cluster, &gw, 0).await;
    let (_, gone) = (gw.name_unnamed(admin(TENANT), NS, id, "a").await).unwrap();
    assert!(!gone);
    assert!(ended_ms(&gw, id).is_some());

    let id = replaced(&cluster, &gw, 0).await;
    let until = gw.remove_unnamed(admin(TENANT), NS, id).await.unwrap();
    let ended = ended_ms(&gw, id).expect("it is over");
    assert_eq!(until, Some(ended + 2192 * 24 * HOUR_MS));
    assert!(gw.remove_unnamed(admin(TENANT), NS, id).await.is_err());

    tagged.0.store(false, Ordering::SeqCst);
    let id = replaced(&cluster, &gw, 0).await;
    let until = gw.remove_unnamed(admin(TENANT), NS, id).await.unwrap();
    assert_eq!(until, None);
    assert!(!unnamed(&gw).await.contains(&id));
}

/// `I-C2`, ADR-010 T1, T3, T4. Where HIPAA applies, whatever a tenant ends has no name any more and
/// keeps its row with all that it references, on every node, with the same time.
#[tokio::test(flavor = "multi_thread")]
async fn what_hipaa_applies_to_stays_when_it_is_deleted() {
    for how in 0..4 {
        let cluster = Cluster::new();
        let (a, b) = (cluster.live(), cluster.live());
        tag(&[&a, &b]);
        let before = now_ms();
        let id = end(&a, how).await;
        let after = now_ms();
        let left: Vec<_> = names(&b).await.into_iter().map(|n| n.0).collect();
        assert_eq!(left.len(), usize::from(how == 3), "{how}: {left:?}");
        assert_eq!(unnamed(&b).await, [id], "{how}");
        let ended = [&a, &b].map(|node| ended_ms(node, id).expect("it is over"));
        assert_eq!(ended[0], ended[1], "{how}");
        // The sequence of a write can be a little ahead of the clock.
        assert!((before..after + 1_000).contains(&ended[0]), "{how}");
        // To delete it again does nothing. (With rights it is not there for anybody.)
        let again = a.delete(unidentified(TENANT), NS, id).await;
        assert!(again.is_ok(), "{how}: {again:?}");
        assert_eq!(ended_ms(&a, id), Some(ended[0]), "{how}");
    }
}

/// T4: it is asked after the wait that each delete has, and without an answer nothing is deleted.
/// Without the tag an object goes at once.
#[tokio::test(flavor = "multi_thread")]
async fn without_the_tag_a_deleted_object_goes() {
    let cluster = Cluster::new();
    let gw = cluster.live();
    let tagged = tag(&[&gw]);
    tagged.0.store(false, Ordering::SeqCst);
    for how in 0..3 {
        end(&gw, how).await;
        assert_eq!(unnamed(&gw).await, [], "{how}");
    }
    let id = put(&gw, "k").await;
    tagged.1.store(false, Ordering::SeqCst);
    assert!(gw.delete(unidentified(TENANT), NS, id).await.is_err());
    tagged.1.store(true, Ordering::SeqCst);
    assert_eq!(ended_ms(&gw, id), None);
    assert_eq!(names(&gw).await.len(), 1);
}

/// T5, T6: the sweep leaves it where it is for six years, and then removes it. It does not remove
/// it before, nor without a clock that the other nodes agree with, nor under another leader.
#[tokio::test(flavor = "multi_thread")]
async fn what_hipaa_applies_to_leaves_after_six_years() {
    let cluster = Cluster::new();
    let (gw, other) = (cluster.live(), cluster.live());
    tag(&[&gw, &other]);
    let id = end(&gw, 0).await;
    let ended = ended_ms(&gw, id).unwrap();
    let mut sweep = Sweep::on(&cluster, gw);
    let six_years = 2192 * 24 * 3600 * 1000;
    sweep.after(Duration::ZERO).await;
    let clocks = [None, Some(ended), Some(ended + six_years - 1)];
    for clock in clocks {
        *sweep.clock.lock().unwrap() = clock;
        assert_eq!(sweep.after(KEEP * 9).await, 0, "{clock:?}");
        assert_eq!(sweep.of.waiting.get(), 0, "it waits for no round");
        // A quota counts it all the time (T6).
        let counts = sweep.of.gateway.compositions_handle().counts(NS);
        assert_eq!(counts.unwrap().replaced(), 4);
    }
    *sweep.clock.lock().unwrap() = Some(ended + six_years);
    sweep.leads.lock().unwrap().clear();
    assert_eq!(sweep.after(KEEP).await, 0);
    *sweep.leads.lock().unwrap() = cluster.shards.clone();
    assert_eq!(sweep.after(KEEP).await, 1);
    assert_eq!(unnamed(&other).await, []);
    assert_eq!(sweep.after(KEEP).await, 0);
}

/// T2: a tag that comes while a replaced object waits for its time keeps it, and if the control
/// plane does not say what holds now, nothing goes.
#[tokio::test(flavor = "multi_thread")]
async fn a_tag_that_comes_later_keeps_what_is_still_there() {
    let cluster = Cluster::new();
    let gw = cluster.live();
    let tagged = tag(&[&gw]);
    tagged.0.store(false, Ordering::SeqCst);
    let id = end(&gw, 3).await;
    let mut sweep = Sweep::on(&cluster, gw);
    sweep.after(Duration::ZERO).await;
    assert_eq!(sweep.of.waiting.get(), 1);
    tagged.1.store(false, Ordering::SeqCst);
    let now = sweep.began + KEEP;
    assert!(sweep.of.round(&mut sweep.seen, now).await.is_err());
    tagged.1.store(true, Ordering::SeqCst);
    tagged.0.store(true, Ordering::SeqCst);
    assert_eq!(sweep.after(KEEP).await, 0);
    assert!(ended_ms(&sweep.of.gateway, id).is_some());
}

/// T3: the tenant's admin sees it, gives its content a name again, and cannot remove it.
#[tokio::test(flavor = "multi_thread")]
async fn the_admin_cannot_remove_what_hipaa_keeps() {
    let cluster = Cluster::new();
    let gw = cluster.live();
    tag(&[&gw]);
    let id = end(&gw, 0).await;
    let refused = gw.remove_unnamed(admin(TENANT), NS, id).await;
    let Err(GatewayError::InvalidArgument(why)) = refused else {
        panic!("{refused:?}");
    };
    let over_since = ended_ms(&gw, id).unwrap();
    let until = over_since / 1000 + 2192 * 24 * 3600;
    assert!(why.contains(&until.to_string()), "{why}");
    let (made, gone) = (gw.name_unnamed(admin(TENANT), NS, id, "back").await).unwrap();
    assert!(!gone);
    assert_eq!(read(&gw, made).await.unwrap().data, b"data");
    assert_eq!(unnamed(&gw).await, [id]);
    assert_eq!(ended_ms(&gw, id), Some(over_since));
}

fn now_ms() -> u64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    u64::try_from(since.unwrap().as_millis()).unwrap()
}

struct Sweep {
    of: ReplacedSweep,
    fence: Arc<ReclaimFence>,
    leads: Arc<Mutex<Vec<ShardId>>>,
    clock: Arc<Mutex<Option<u64>>>,
    seen: HashMap<CompositionId, Instant>,
    began: Instant,
}

impl Sweep {
    /// On a node that leads every shard.
    fn on(cluster: &Cluster, gateway: InMemoryGateway) -> Self {
        let fence = Arc::new(ReclaimFence::open_without_holds());
        let leads = Arc::new(Mutex::new(cluster.shards.clone()));
        let clock = Arc::new(Mutex::new(Some(0)));
        let of = ReplacedSweep {
            gateway: Arc::new(gateway),
            leads: {
                let leads = Arc::clone(&leads);
                Arc::new(move || leads.lock().unwrap().clone())
            },
            fence: Arc::clone(&fence),
            keep: KEEP,
            clock: {
                let clock = Arc::clone(&clock);
                Arc::new(move || *clock.lock().unwrap())
            },
            waiting: prometheus::IntGauge::new("waiting", "rows").unwrap(),
            removed: prometheus::IntCounter::new("removed", "rows").unwrap(),
        };
        Self {
            of,
            fence,
            leads,
            clock,
            seen: HashMap::new(),
            began: Instant::now(),
        }
    }

    /// How many a round removes so long after the beginning.
    async fn after(&mut self, wait: Duration) -> u64 {
        let now = self.began + wait;
        self.of.round(&mut self.seen, now).await.unwrap()
    }
}

/// `n` names, each written twice, and an object that never had one.
async fn replaced(cluster: &Cluster, gw: &InMemoryGateway, n: usize) -> CompositionId {
    let nameless = write(None, WriteSurface::Native);
    // The gateway makes none any more.
    assert!(gw.write(nameless).await.is_err());
    let id = CompositionId(uuid::Uuid::new_v4());
    let payload = kiseki_composition::encode_composition_create_payload(id, NS, 4, None, &[], None);
    let key = kiseki_composition::composition::composition_hash_key(NS, id);
    let shards = cluster.map.get(&NS.0.to_string(), TENANT).unwrap().shards;
    // The last one that begins at or before the key.
    let shard = shards.iter().filter(|s| s.range_start <= key);
    let shard = shard.max_by_key(|s| s.range_start).unwrap().shard_id;
    let kind = kiseki_log::delta::OperationType::Create;
    let entry = kiseki_composition::log_bridge::build_chunk_and_delta_request(
        shard,
        TENANT,
        kind,
        key,
        vec![],
        payload,
        vec![],
    );
    cluster.log.append_chunk_and_delta(entry).await.unwrap();
    for i in 0..n {
        put(gw, &format!("k{i}")).await;
        put(gw, &format!("k{i}")).await;
    }
    while gw.compositions_handle().get(id).is_err() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    id
}

/// ADR-040 D12. What was replaced leaves on every node when its time is over, and what
/// has a name, or never had one, stays.
#[tokio::test(flavor = "multi_thread")]
async fn replaced_objects_leave_after_their_time() {
    let cluster = Cluster::new();
    let (a, b) = (cluster.live(), cluster.live());
    let nameless = replaced(&cluster, &a, 12).await;
    let listed = b.unnamed_objects(admin(TENANT), NS, None, 99).await;
    let (over, never): (Vec<_>, Vec<_>) = listed.unwrap().into_iter().partition(|o| o.replaced);
    assert_eq!((over.len(), never[0].id), (12, nameless));
    assert_eq!(never.len(), 1);
    let mut sweep = Sweep::on(&cluster, a);
    assert_eq!(sweep.after(Duration::ZERO).await, 0);
    assert_eq!(sweep.of.waiting.get(), 12);
    assert_eq!(sweep.after(Duration::from_secs(299)).await, 0);
    assert_eq!(sweep.after(KEEP).await, 12);
    assert_eq!((sweep.of.waiting.get(), sweep.of.removed.get()), (0, 12));
    assert_eq!(unnamed(&b).await, [nameless]);
    let there = names(&b).await;
    assert_eq!(there.len(), 12);
    for (_, object, _) in there {
        assert_eq!(read(&b, object).await.unwrap().data, b"data");
    }
}

/// Nothing goes while there is a hold, and it all goes when it has ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_keeps_what_was_replaced() {
    let cluster = Cluster::new();
    let gw = cluster.live();
    replaced(&cluster, &gw, 3).await;
    let mut sweep = Sweep::on(&cluster, gw);
    sweep.after(Duration::ZERO).await;
    sweep.fence.set_held(1);
    assert_eq!(sweep.after(KEEP).await, 0);
    assert_eq!(sweep.of.waiting.get(), 3);
    sweep.fence.set_held(0);
    assert_eq!(sweep.after(KEEP).await, 3);
}

/// `I-O6`, ADR-025 W5: what is in a shard in maintenance waits, and nothing else does: neither
/// for it, nor because so many of these could not be removed.
#[tokio::test(flavor = "multi_thread")]
async fn what_was_replaced_waits_for_the_maintenance_of_its_shard() {
    let cluster = Cluster::new();
    let gw = cluster.live();
    replaced(&cluster, &gw, 24).await;
    // Which shards they are in is chance, so not each has one.
    let listed = gw.unnamed_objects(admin(TENANT), NS, None, 99).await;
    let one = listed.unwrap().into_iter().find(|o| o.replaced).unwrap();
    let shard = shard_of(&gw, one.id);
    let mut sweep = Sweep::on(&cluster, gw);
    sweep.after(Duration::ZERO).await;
    let mark = cluster.log.maintenance().unwrap();
    let shards = [shard.0].into();
    mark.set(kiseki_log::maintenance::InMaintenance { all: false, shards });
    let removed = sweep.after(KEEP).await;
    let waits = 24 - removed;
    assert!(removed > 0 && waits > 0, "{removed} of 24");
    assert_eq!(sweep.of.waiting.get(), i64::try_from(waits).unwrap());
    mark.set(kiseki_log::maintenance::InMaintenance::default());
    assert_eq!(sweep.after(KEEP).await, waits);
}

/// A node removes what is in the shards that it leads. The time begins anew when it leads
/// one again.
#[tokio::test(flavor = "multi_thread")]
async fn the_leader_removes_what_was_replaced() {
    let cluster = Cluster::new();
    let gw = cluster.live();
    replaced(&cluster, &gw, 12).await;
    let mut sweep = Sweep::on(&cluster, gw);
    sweep.after(Duration::ZERO).await;
    sweep.leads.lock().unwrap().clear();
    assert_eq!(sweep.after(KEEP).await, 0);
    assert_eq!(sweep.of.waiting.get(), 0);
    *sweep.leads.lock().unwrap() = cluster.shards.clone();
    assert_eq!(sweep.after(KEEP).await, 0);
    assert_eq!(sweep.after(KEEP + KEEP).await, 12);
}

/// Of a namespace that is not known here, nobody can say that it keeps none.
#[tokio::test(flavor = "multi_thread")]
async fn versions_stay_where_they_are_kept() {
    let cluster = Cluster::new();
    for keeps in [Some(true), None] {
        let gw = cluster.live();
        replaced(&cluster, &gw, 2).await;
        let store = gw.compositions_handle();
        let known = store.namespace(NS).unwrap();
        store.remove_namespace(NS).unwrap();
        if let Some(versioning_enabled) = keeps {
            store.add_namespace(kiseki_composition::namespace::Namespace {
                versioning_enabled,
                ..known
            });
        }
        let mut sweep = Sweep::on(&cluster, gw);
        sweep.after(Duration::ZERO).await;
        assert_eq!(sweep.after(KEEP).await, 0, "{keeps:?}");
        assert_eq!(sweep.of.waiting.get(), 0, "{keeps:?}");
    }
}

/// ADR-059 D1. A name is given to the content, on a node that did not store
/// it, and nothing that has the name loses it.
#[tokio::test(flavor = "multi_thread")]
async fn the_admin_gives_an_object_a_name() {
    let cluster = Cluster::new();
    let (a, b) = (cluster.live(), cluster.live());
    let old = WriteRequest {
        content_type: Some("text/plain".into()),
        ..write(Some("k"), WriteSurface::Nfs)
    };
    let old = a.write(old).await.unwrap().composition_id;
    let new = WriteRequest {
        data: b"new".to_vec(),
        ..write(Some("k"), WriteSurface::Nfs)
    };
    let new = a.write(new).await.unwrap().composition_id;

    let taken = b.name_unnamed(admin(TENANT), NS, old, "k").await;
    // The answer goes to the audit log too: no name in it (I-A3).
    let Err(GatewayError::PreconditionFailed(why)) = taken else {
        panic!("{taken:?}");
    };
    assert!(!why.contains('"'), "{why}");
    assert_eq!(read(&b, new).await.unwrap().data, b"new");
    assert_eq!(unnamed(&b).await, [old]);

    let (made, gone) = b
        .name_unnamed(admin(TENANT), NS, old, "back")
        .await
        .unwrap();
    assert!(gone);
    assert_eq!(unnamed(&a).await, []);
    let there = names(&a).await;
    let there: Vec<_> = there.iter().map(|n| (n.0.as_str(), n.1)).collect();
    assert_eq!(there, [("back", made), ("k", new)]);
    let back = read(&a, made).await.unwrap();
    assert_eq!(back.data, b"data");
    assert_eq!(back.content_type.as_deref(), Some("text/plain"));
}

/// @lemma I-Acc10. Whoever has every right in the tenant may still not look at them,
/// name one or remove one.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_but_the_admin_reaches_what_has_no_name() {
    let gw = Cluster::new().live();
    let old = put(&gw, "k").await;
    put(&gw, "k").await;
    let who = unidentified(TENANT);
    let refused = [
        gw.unnamed_objects(who, NS, None, 9).await.map(|_| ()),
        gw.name_unnamed(who, NS, old, "n").await.map(|_| ()),
        gw.remove_unnamed(who, NS, old).await.map(|_| ()),
    ];
    for refused in refused {
        assert!(
            matches!(refused, Err(GatewayError::AccessDenied)),
            "{refused:?}"
        );
    }
    assert_eq!(unnamed(&gw).await, [old]);
}

/// The nameless copy goes when the object is stored under its name, and no call changes the
/// list of a file: with an empty one nobody could reach it ever again.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_is_not_given_a_name_that_nobody_could_read_it_by() {
    let cluster = Cluster::new();
    let rights = lists::Kept::stored(vec![lists::anybody_does_everything()]);
    let gw = cluster.live();
    gw.set_rights_source(Arc::clone(&rights) as _);
    let old = put(&gw, "k").await;
    put(&gw, "k").await;
    for source in [Source::Nothing, Source::Stored] {
        rights.set(Some((Vec::new(), source)));
        let refused = gw.name_unnamed(admin(TENANT), NS, old, "n").await;
        assert!(
            matches!(refused, Err(GatewayError::InvalidArgument(_))),
            "{refused:?}"
        );
        assert_eq!(unnamed(&gw).await, [old]);
    }
    rights.set(Some((
        vec![lists::anybody_does_everything()],
        Source::Stored,
    )));
    let (_, gone) = gw.name_unnamed(admin(TENANT), NS, old, "n").await.unwrap();
    assert!(gone);
}

/// What is stored again is in memory as a whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_object_is_not_given_a_name() {
    use kiseki_gateway::mem_gateway::unnamed::NAMED_AGAIN_MAX;
    let gw = Cluster::new().live();
    let large = gw.compositions_handle();
    let large = large.create(NS, Vec::new(), NAMED_AGAIN_MAX + 1).unwrap();
    let refused = gw.name_unnamed(admin(TENANT), NS, large, "n").await;
    assert!(
        matches!(refused, Err(GatewayError::InvalidArgument(_))),
        "{refused:?}"
    );
    gw.remove_unnamed(admin(TENANT), NS, large).await.unwrap();
}

/// @lemma I-Acc10. While an object is renamed it has a name at every instant,
/// so nobody removes it by office, and it is there for whoever has its id.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_that_is_being_renamed_has_a_name() {
    let cluster = Cluster::new();
    let gw = Arc::new(cluster.live());
    let [one, two, _] = cluster.three_names(&gw).await;
    let there = names(&gw).await;
    let file = |name: &str| there.iter().find(|n| n.0 == name).unwrap().2;
    let id = file(&one);
    gw.change_name(
        unidentified(TENANT),
        change(1, file(&two), &two, None),
        &Sends::default(),
    )
    .await
    .unwrap();
    let renaming = tokio::spawn({
        let gw = Arc::clone(&gw);
        async move {
            let (mut from, mut to) = (one, two);
            for n in 0..150 {
                let renamed = change(10 + n, id, &from, Some(&to));
                gw.change_name(unidentified(TENANT), renamed, &Sends::default())
                    .await
                    .unwrap();
                std::mem::swap(&mut from, &mut to);
            }
        }
    });
    let renaming = Arc::new(renaming);
    // Several ask at once: a rename has to come between two looks of one of them.
    let asking = (0..4).map(|_| {
        let (gw, renaming) = (Arc::clone(&gw), Arc::clone(&renaming));
        tokio::spawn(async move {
            let mut asked = 0;
            while !renaming.is_finished() {
                let refused = gw.remove_unnamed(admin(TENANT), NS, id).await;
                assert!(
                    matches!(refused, Err(GatewayError::NotFound(_))),
                    "{refused:?}"
                );
                let surface = kiseki_gateway::ops::ReadSurface::Object;
                let who = unidentified(TENANT);
                let name = gw.current_name(who, NS, id, surface).await.unwrap();
                assert!(name.is_some(), "after {asked}");
                asked += 1;
                // Nothing above waits, and there may be no thread left for the rename.
                tokio::task::yield_now().await;
            }
            asked
        })
    });
    let mut asked = 0;
    for asking in asking.collect::<Vec<_>>() {
        asked += asking.await.unwrap();
    }
    let renamed = Arc::into_inner(renaming).unwrap().await;
    renamed.unwrap();
    assert!(asked > 20, "{asked}");
}

/// A name that is not there may be missing only because this node stopped to
/// follow a shard of the namespace. What it does with others says nothing.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_halt_in_the_namespace_hides_a_name() {
    use kiseki_composition::persistent::HydrationBatch;
    let cluster = Cluster::new();
    let gw = cluster.live();
    let halt = |shard_id| {
        let halt = HydrationBatch {
            shard_id,
            puts: Vec::new(),
            removes: Vec::new(),
            owned: Vec::new(),
            name_ops: Vec::new(),
            namespaces: Vec::new(),
            new_last_applied_seq: kiseki_common::ids::SequenceNumber(0),
            stuck_state: None,
            halted: Some(true),
            migrated_chunk_evictions: Vec::new(),
            gone: JudgedBy::default(),
            as_files: Vec::new(),
        };
        let store = gw.compositions_handle();
        store
            .with_storage_locked(|s| s.apply_hydration_batch(halt))
            .unwrap();
    };
    let absent = || gw.lookup_object_by_name(unidentified(TENANT), NS, "absent");
    halt(ShardId(uuid::Uuid::from_u128(0xF0)));
    assert_eq!(absent().await.unwrap(), None);
    halt(*cluster.shards.last().unwrap());
    let refused = absent().await;
    assert!(
        matches!(refused, Err(GatewayError::ServiceUnavailable(_))),
        "{refused:?}"
    );
}

/// @lemma I-Acc10. By office the admin names or removes only what no name leads
/// to, and only of the own tenant: the rest is for whoever has the right.
#[tokio::test(flavor = "multi_thread")]
async fn only_an_object_without_a_name_is_named_or_removed_by_office() {
    let cluster = Cluster::new();
    let (a, b) = (cluster.live(), cluster.live());
    let a = Arc::new(a);
    directory_and_link(&a).await;
    b.posix_read_floor(NS).await.unwrap();
    let rows = b.compositions_handle().list_by_namespace(NS).unwrap();
    let others = rows.iter().filter(|row| !row.node.is_file());
    let others: Vec<_> = others.map(|row| row.id).collect();
    assert_eq!(others.len(), 2);
    // An S3 PUT takes the link's name away. The link is no object all the same.
    put(&a, "l").await;
    let old = put(&a, "k").await;
    let named = put(&a, "k").await;
    let none = CompositionId(uuid::Uuid::from_u128(5));
    let stranger = OrgId(uuid::Uuid::from_u128(8));
    for id in [named, none].into_iter().chain(others) {
        let refused = b.remove_unnamed(admin(TENANT), NS, id).await;
        assert!(
            matches!(refused, Err(GatewayError::NotFound(_))),
            "{refused:?}"
        );
        let refused = b.name_unnamed(admin(TENANT), NS, id, "n").await;
        assert!(
            matches!(refused, Err(GatewayError::NotFound(_))),
            "{refused:?}"
        );
    }
    let refused = b.remove_unnamed(admin(stranger), NS, old).await;
    assert!(
        matches!(refused, Err(GatewayError::NamespaceNotFound(_))),
        "{refused:?}"
    );
    assert_eq!(unnamed(&b).await, [old]);

    b.remove_unnamed(admin(TENANT), NS, old).await.unwrap();
    assert_eq!(unnamed(&a).await, []);
    assert!(a.compositions_handle().get(old).is_err());
    assert_eq!(read(&a, named).await.unwrap().data, b"data");
}

/// The gateway's view of a control plane that has recorded a split, or not yet.
struct Control {
    map: Arc<NamespaceShardMapStore>,
    /// What to record once it is asked: the shard that was split, where, and the
    /// new one.
    split: std::sync::Mutex<Option<(ShardId, [u8; 32], ShardId)>>,
    asked: std::sync::atomic::AtomicU64,
}

#[async_trait::async_trait]
impl kiseki_gateway::mem_gateway::ControlReadIndex for Control {
    async fn read_index(&self) -> Result<u64, String> {
        self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some((of, at, new)) = self.split.lock().unwrap().take() {
            let new = (new, NodeId(1), vec![NodeId(1)]);
            self.map.record_split(&NS.0.to_string(), of, at, new);
        }
        Ok(0)
    }
    fn applied_index(&self) -> u64 {
        0
    }
    async fn staleness_terms(
        &self,
        _: NamespaceId,
        _: OrgId,
    ) -> kiseki_gateway::mem_gateway::StalenessTerms {
        kiseki_gateway::mem_gateway::StalenessTerms::default()
    }
}

fn key_of(name: &str) -> [u8; 32] {
    let keys = futures::executor::block_on(hydrate::tenant_keys().name_key(TENANT)).unwrap();
    keys.token(NS, name).0
}

impl Cluster {
    fn shard_of_key(&self, key: &[u8; 32]) -> ShardId {
        let map = self.map.get(&NS.0.to_string(), TENANT).unwrap();
        kiseki_control::shard_topology::route_to_shard(&map, key).unwrap()
    }

    /// Cut the shard of `key` in two, so that the new one starts with it. The map
    /// does not have it yet.
    fn split_at(&self, key: [u8; 32]) -> (ShardId, [u8; 32], ShardId) {
        let (of, new) = (self.shard_of_key(&key), ShardId(uuid::Uuid::from_u128(99)));
        let ranges = self.map.get(&NS.0.to_string(), TENANT).unwrap().shards;
        let old = ranges.iter().find(|r| r.shard_id == of).unwrap();
        (self.log).create_shard(new, TENANT, NodeId(1), ShardConfig::default());
        self.log.update_shard_range(new, key, old.range_end);
        self.log.update_shard_range(of, old.range_start, key);
        (of, key, new)
    }

    /// Apply all that the shard has now.
    async fn apply(&self, gw: &InMemoryGateway, shard: ShardId) {
        let mut hydrator = CompositionHydrator::new(gw.compositions_handle(), shard)
            .with_name_keys(hydrate::tenant_keys());
        while hydrator.poll(self.log.as_ref()).await > 0 {}
    }
}

fn late(answer: &Result<(), GatewayError>) {
    assert!(
        matches!(answer, Err(GatewayError::ServiceUnavailable(_))),
        "{answer:?}"
    );
}

/// @lemma I-Acc3. Before a change is judged, this node has every change about its
/// name and the directories above it, from whatever shards those are in. A shard
/// that has none of them is not waited for.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_waits_for_what_is_said_about_its_name_and_above() {
    let cluster = Cluster::new();
    let writer = cluster.live();
    // Three names in three shards.
    let shard = |name: &str| cluster.shard_of_key(&key_of(name));
    let find = |under: &str, not: &[ShardId]| {
        let names = (0..200).map(|n| format!("{under}x{n}"));
        let mut names = names.filter(|name| !not.contains(&shard(name)));
        names.next().unwrap()
    };
    let dir = find("", &[]);
    let file = find(&format!("{dir}/"), &[shard(&dir)]);
    let other = find("", &[shard(&dir), shard(&file)]);
    let made = writer
        .create_node(unidentified(TENANT), NS, &dir, NodeCreate::default())
        .await;
    made.unwrap();
    put(&writer, &file).await;
    put(&writer, &other).await;

    let gw = cluster.node();
    let barrier = |name: String| {
        let gw = &gw;
        async move { gw.await_rights_barrier(TENANT, NS, &name).await }
    };
    late(&barrier(file.clone()).await);
    cluster.apply(&gw, shard(&file)).await;
    // It has the file, and not yet the directory.
    late(&barrier(file.clone()).await);
    // Nor is it enough to have what is right above the name.
    let below = find(&format!("{file}/"), &[shard(&dir), shard(&other)]);
    late(&barrier(below).await);
    cluster.apply(&gw, shard(&dir)).await;
    barrier(file.clone()).await.unwrap();
    // Nobody waited for the third shard, and a name in it does.
    late(&barrier(other).await);

    // A namespace of nobody's, and one of another tenant's.
    let foreign = OrgId(uuid::Uuid::from_u128(8));
    for (tenant, ns) in [
        (foreign, NS),
        (TENANT, NamespaceId(uuid::Uuid::from_u128(9))),
    ] {
        let refused = gw.await_rights_barrier(tenant, ns, &file).await;
        assert!(matches!(refused, Err(GatewayError::ServiceUnavailable(_))));
    }
}

/// ADR-059 D7: a list says up to where its maker had seen each shard, those that
/// the namespace's own is not among too.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_says_what_is_in_every_shard_now() {
    use kiseki_gateway::mem_gateway::rights::SeenNow as _;
    let cluster = Cluster::new();
    let writer = cluster.live();
    cluster.three_names(&writer).await;
    let gw = cluster.node();
    let unsure = gw.seen_now(TENANT, NS).await;
    late(&unsure.map(drop));

    let seen = writer.seen_now(TENANT, NS).await.unwrap();
    let mut tips = Vec::new();
    for shard in &cluster.shards {
        tips.push((*shard, cluster.log.read_index(*shard).await.unwrap()));
    }
    assert!(tips.iter().filter(|(_, tip)| tip.0 > 0).count() > 1);
    assert_eq!(seen, kiseki_composition::rights::JudgedBy::of(tips));

    let foreign = OrgId(uuid::Uuid::from_u128(8));
    late(&writer.seen_now(foreign, NS).await.map(drop));
    let nowhere = NamespaceId(uuid::Uuid::from_u128(9));
    late(&writer.seen_now(TENANT, nowhere).await.map(drop));
}

/// @lemma I-Acc3. A shard was split and this node has not heard of it. The old one
/// has nothing about the name, truthfully. The new one does.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_with_an_old_map_asks_the_shard_that_has_the_name_now() {
    let cluster = Cluster::new();
    let gw = cluster.node();
    let split = cluster.split_at(key_of("f"));
    let control = Arc::new(Control {
        map: Arc::clone(&cluster.map),
        split: std::sync::Mutex::new(Some(split)),
        asked: std::sync::atomic::AtomicU64::default(),
    });
    // Somebody who knows of the split stores the file in the new shard.
    let there = Cluster {
        log: Arc::clone(&cluster.log),
        map: Arc::new(NamespaceShardMapStore::new()),
        shards: vec![split.2],
        chunks: Arc::clone(&cluster.chunks),
    };
    there
        .map
        .install(cluster.map.get(&NS.0.to_string(), TENANT).unwrap());
    let new = (split.2, NodeId(1), vec![NodeId(1)]);
    (there.map).record_split(&NS.0.to_string(), split.0, split.1, new);
    put(&there.live(), "f").await;

    // Without a control plane nobody says where it is.
    late(&gw.await_rights_barrier(TENANT, NS, "f").await);
    gw.set_control_read_index(Arc::clone(&control) as _);
    late(&gw.await_rights_barrier(TENANT, NS, "f").await);
    assert_eq!(cluster.shard_of_key(&key_of("f")), split.2);
    cluster.apply(&gw, split.2).await;
    gw.await_rights_barrier(TENANT, NS, "f").await.unwrap();
    // Asked for that, and not for every change.
    assert_eq!(control.asked.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// A gateway without a shard map has one shard, and no news of another will come. What
/// that shard says of a key that is not its own is the answer, at once (ADV-033-3).
#[tokio::test(flavor = "multi_thread")]
async fn without_a_map_the_shards_refusal_is_the_answer() {
    let cluster = Cluster::new();
    let gw = cluster.live();
    gw.clear_shard_map();
    (cluster.log).update_shard_range(HOME, [0; 32], [0; 32]);
    for refused in [
        gw.await_rights_barrier(TENANT, NS, "f").await,
        gw.write(write(Some("f"), WriteSurface::S3)).await.map(drop),
    ] {
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("key out of range"), "{refused}");
    }
}

/// @lemma I-Acc3. ADR-059 D7: a directory shuts people out of what is below it, and that
/// can be in another shard. A node that has seen it go away, and not yet what was removed
/// from it before, goes on hiding that.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_that_is_gone_goes_on_hiding_what_was_in_it() {
    use kiseki_common::rights::{Entry, Right, Rights};
    let bobs = |right, applies_to| lists::entry(lists::who("bob"), right, applies_to);
    let rights = lists::Kept::stored(vec![
        Entry {
            rights: Rights::ALL,
            ..lists::entry(lists::who("alice"), Right::Read, lists::ALL_OF_IT)
        },
        bobs(Right::Pass, kiseki_common::rights::AppliesTo::ITSELF),
        bobs(Right::Read, lists::FILES),
    ]);
    for renamed in [false, true] {
        let cluster = Cluster::new();
        let gw = Arc::new(cluster.live());
        gw.set_rights_source(Arc::clone(&rights) as _);
        let alice = kiseki_gateway::nfs_ops::NfsContext::new(
            kiseki_gateway::nfs::NfsGateway::new(Arc::clone(&gw)),
            lists::person("alice"),
            NS,
        );
        let shard = |name: &str| cluster.shard_of_key(&key_of(name));
        let mut names = (0..200).map(|n| format!("a/{n}"));
        let name = names.find(|name| shard(name) != shard("a")).unwrap();
        alice.mkdir("a").await.unwrap();
        let id = write(Some(&name), WriteSurface::S3);
        let id = WriteRequest {
            who: lists::person("alice"),
            ..id
        };
        let id = gw.write(id).await.unwrap().composition_id;
        alice.lookup_by_name(&name).await.unwrap().unwrap();

        let slow = cluster.node();
        slow.set_rights_source(Arc::clone(&rights) as _);
        for shard in &cluster.shards {
            cluster.apply(&slow, *shard).await;
        }
        let reads = |who: &str| {
            slow.read(ReadRequest {
                who: lists::person(who),
                namespace_id: NS,
                composition_id: id,
                offset: 0,
                length: u64::MAX,
                surface: kiseki_gateway::ops::ReadSurface::Object,
            })
        };
        reads("alice").await.unwrap();
        assert!(reads("bob").await.is_err());

        alice.remove_file(&name).await.unwrap();
        if renamed {
            let mut to = (0..200).map(|n| format!("b{n}"));
            let to = to.find(|name| shard(name) == shard("a")).unwrap();
            alice.rename_file("a", &to).await.unwrap();
        } else {
            alice.rmdir("a").await.unwrap();
        }
        cluster.apply(&slow, shard("a")).await;
        assert!(reads("bob").await.is_err(), "renamed: {renamed}");
        // Once it has seen that too, there is nothing to hide.
        cluster.apply(&slow, shard(&name)).await;
        let gone = reads("bob").await.map(|_| ());
        assert!(matches!(gone, Err(GatewayError::NotFound(_))), "{gone:?}");
    }
}

/// `I-SF1`, `I-SF2`, `I-SF7`: how large an object the log takes is said by the shard that the
/// object is in, not by the namespace's own one, and no pool can overrule it.
#[tokio::test(flavor = "multi_thread")]
async fn the_shard_of_the_name_says_what_goes_into_its_log() {
    use kiseki_chunk::pool::AffinityPool;
    use kiseki_chunk::DurabilityStrategy::{Inline, Replication};
    for pools in [false, true] {
        let mut there = Cluster::new();
        if pools {
            let store = ChunkStore::new();
            store.add_pool(AffinityPool::new("small", Inline, 1 << 30));
            let copies = Replication { copies: 3 };
            store.add_pool(AffinityPool::new("large", copies, 1 << 30));
            there.chunks = kiseki_chunk::arc_async(store);
        }
        let dir = tempfile::tempdir().unwrap();
        let small = kiseki_chunk::SmallObjectStore::open(dir.path()).unwrap();
        let gw = there.live().with_inline_threshold(4096, Arc::new(small));
        let key = hydrate::tenant_keys().name_key(TENANT).await.unwrap();
        let map = there.map.get(&NS.0.to_string(), TENANT).unwrap();
        let shard = |name: &str| {
            let key = key.token(NS, name).0;
            kiseki_control::shard_topology::route_to_shard(&map, &key).unwrap()
        };
        let first = "name-0".to_owned();
        let mut others = (1..100).map(|n| format!("name-{n}"));
        let other = others.find(|n| shard(n) != shard(&first)).unwrap();
        gw.set_shard_inline_threshold(HOME, 1 << 16);
        gw.set_shard_inline_threshold(shard(&first), 1 << 16);
        gw.set_shard_inline_threshold(shard(&other), 128);
        for (name, bytes, chunk) in [(&first, 1000, 0), (&other, 1001, 1), (&other, 100, 0)] {
            let mut request = write(Some(name), WriteSurface::S3);
            request.data = vec![7; bytes];
            let _ = gw.write(request).await.unwrap();
            let pool = there.chunks.snapshot_pools().await;
            let stored = there.chunks.list_chunk_ids().await.len();
            assert_eq!(stored, chunk, "{name} {bytes} {pool:?}");
            for id in there.chunks.list_chunk_ids().await {
                let _ = there.chunks.delete_chunk_force(&id).await;
            }
        }
    }
}
