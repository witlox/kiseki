//! @lemma I-Acc7. What is made gets a rights list, and keeps it. ADR-059 D5.
#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;

use kiseki_chunk::store::ChunkStore;
use kiseki_chunk::AsyncChunkOps;
use kiseki_common::ids::{CompositionId, NamespaceId, NodeId, OrgId, ShardId};
use kiseki_common::rights::{
    granted, AppliesTo, Entry, Identity, NamespaceRights, Place, Requester, Right, Rights, Source,
    Who,
};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::look::Looked;
use kiseki_composition::naming::NameKeySource as _;
use kiseki_composition::node::{NameCondition, NamedChange, NodeCreate, NodeKind};
use kiseki_composition::rights::JudgedBy;
use kiseki_composition::HydratorRegistry;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::rights::{MayMake, NamespaceNow, RightsSource, RightsUnavailable};
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::ops::{GatewayOps as _, Sends, WriteConditional, WriteRequest, WriteSurface};
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::LogOps;
use kiseki_log::MemShardStore;

const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(1));
const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));
const SHARD: ShardId = ShardId(uuid::Uuid::from_u128(1));

/// The namespace's rights, as the control plane would have them.
#[derive(Default)]
struct Kept {
    now: Mutex<Option<(Vec<Entry>, Source)>>,
    judged_by: Mutex<JudgedBy>,
    /// What happens elsewhere while the next one who asks is waiting.
    meanwhile: Mutex<Option<Elsewhere>>,
}

type Elsewhere = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

impl Kept {
    fn stored(list: Vec<Entry>) -> Arc<Self> {
        let kept = Self::default();
        kept.set(Some((list, Source::Stored)));
        Arc::new(kept)
    }

    fn set(&self, now: Option<(Vec<Entry>, Source)>) {
        *self.now.lock().unwrap() = now;
    }
}

#[async_trait::async_trait]
impl RightsSource for Kept {
    async fn namespace(
        &self,
        _: OrgId,
        _: NamespaceId,
        _: Duration,
    ) -> Result<NamespaceNow, RightsUnavailable> {
        let meanwhile = self.meanwhile.lock().unwrap().take();
        if let Some(meanwhile) = meanwhile {
            meanwhile.await;
        }
        let now = self.now.lock().unwrap().clone();
        let (list, source) = now.ok_or(RightsUnavailable)?;
        Ok(NamespaceNow {
            rights: NamespaceRights { list, policy: None },
            source,
            judged_by: self.judged_by.lock().unwrap().clone(),
        })
    }

    async fn new_namespace(&self, _: &Requester) -> Result<MayMake, RightsUnavailable> {
        Err(RightsUnavailable)
    }
}

/// One log, and chunks that all of its nodes reach.
struct Cluster {
    log: Arc<MemShardStore>,
    chunks: Arc<dyn AsyncChunkOps>,
}

impl Cluster {
    fn new() -> Self {
        let log = Arc::new(MemShardStore::new());
        log.create_shard(SHARD, TENANT, NodeId(1), ShardConfig::default());
        let chunks = kiseki_chunk::arc_async(ChunkStore::new());
        Self { log, chunks }
    }

    /// A node that applies nothing until it is told to follow.
    fn node(&self) -> InMemoryGateway {
        let log = Arc::clone(&self.log) as Arc<dyn LogOps + Send + Sync>;
        let store = CompositionStore::new().with_log(log);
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
        InMemoryGateway::new(store, Arc::clone(&self.chunks), key)
            .with_tenant_keys(hydrate::tenant_keys())
    }

    fn follow(&self, gw: &InMemoryGateway) {
        HydratorRegistry::new(gw.compositions_handle(), Arc::clone(&self.log) as _, None)
            .with_name_keys(hydrate::tenant_keys())
            .register(SHARD);
    }

    /// Apply what the log has now, and no more.
    async fn catch_up(&self, gw: &InMemoryGateway) {
        let store = gw.compositions_handle();
        let mut hydrator = kiseki_composition::CompositionHydrator::new(store, SHARD)
            .with_name_keys(hydrate::tenant_keys());
        while hydrator.poll(self.log.as_ref()).await > 0 {}
    }

    /// A node that follows the log and goes by `rights`.
    fn live(&self, rights: &Arc<Kept>) -> InMemoryGateway {
        let gw = self.node();
        self.follow(&gw);
        gw.set_rights_source(Arc::clone(rights) as _);
        gw
    }
}

fn person(name: &str) -> Requester {
    let identity = Identity {
        issuer: "https://login.example".into(),
        subject: name.into(),
        groups: Vec::new(),
    };
    Requester::identified(TENANT, identity)
}

fn who(name: &str) -> Who {
    Who::Identity {
        issuer: "https://login.example".into(),
        subject: name.into(),
    }
}

fn entry(who: Who, right: Right, applies_to: AppliesTo) -> Entry {
    Entry {
        who,
        allow: true,
        rights: Rights::of(&[right]),
        applies_to,
    }
}

const FILES: AppliesTo = AppliesTo {
    itself: false,
    files: true,
    directories: false,
};
const BELOW: AppliesTo = AppliesTo {
    directories: true,
    ..FILES
};
const ALL_OF_IT: AppliesTo = AppliesTo {
    itself: true,
    ..BELOW
};

/// The entry of whoever made a file.
fn made_file(name: &str) -> Entry {
    let rights = [
        Right::Read,
        Right::Write,
        Right::Delete,
        Right::ChangeRights,
    ];
    Entry {
        who: who(name),
        allow: true,
        rights: Rights::of(&rights),
        applies_to: AppliesTo::ITSELF,
    }
}

fn made_directory(name: &str) -> Entry {
    Entry {
        rights: Rights::ALL,
        applies_to: ALL_OF_IT,
        ..made_file(name)
    }
}

/// The list that the row of `name` has, once this node has applied `id`.
async fn list_of(
    gw: &InMemoryGateway,
    name: &str,
    id: Option<CompositionId>,
) -> Option<Vec<Entry>> {
    let store = gw.compositions_handle();
    let key = hydrate::tenant_keys().name_key(TENANT).await.unwrap();
    for _ in 0..500 {
        let look = store.look(NS, name, &JudgedBy::default(), &[SHARD], key.as_ref());
        if let Looked::All(look) = look.unwrap() {
            let there = look.there.filter(|t| id.is_none_or(|id| t.object.id == id));
            if let Some(there) = there {
                return there.list;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{name} was never applied");
}

async fn write(
    gw: &InMemoryGateway,
    who: &Requester,
    name: &str,
    content_type: Option<&str>,
) -> Result<CompositionId, GatewayError> {
    let written = gw.write(request(who, name, content_type));
    written.await.map(|w| w.composition_id)
}

fn request(who: &Requester, name: &str, content_type: Option<&str>) -> WriteRequest {
    WriteRequest {
        who: who.clone(),
        namespace_id: NS,
        data: b"data".to_vec(),
        name: Some(name.to_owned()),
        conditional: None,
        workflow_ref: None,
        idempotency_key: None,
        forwarded_from_node: None,
        comp_id_override: None,
        tier: None,
        surface: WriteSurface::S3,
        continues: None,
        content_type: content_type.map(str::to_owned),
    }
}

/// A PUT, and the list that its row has.
async fn put(gw: &InMemoryGateway, who: &Requester, name: &str) -> Option<Vec<Entry>> {
    let id = write(gw, who, name, None).await.unwrap();
    list_of(gw, name, Some(id)).await
}

async fn mkdir(gw: &InMemoryGateway, who: &Requester, name: &str) -> Option<Vec<Entry>> {
    let node = NodeCreate {
        kind: NodeKind::Directory,
        ..NodeCreate::default()
    };
    gw.create_node(who, NS, name, node).await.unwrap();
    list_of(gw, name, None).await
}

async fn rename(gw: &InMemoryGateway, who: &Requester, from: &str, to: &str) {
    change(gw, who, from, Some(to)).await;
}

async fn remove(gw: &InMemoryGateway, who: &Requester, name: &str) {
    change(gw, who, name, None).await;
}

async fn change(gw: &InMemoryGateway, who: &Requester, from: &str, to: Option<&str>) {
    let files = gw.list_files(who, NS).await.unwrap();
    let file = files.iter().find(|f| f.name == from).unwrap().file;
    let change = NamedChange {
        id: uuid::Uuid::new_v4(),
        namespace_id: NS,
        file,
        name: from.into(),
        to: to.map(str::to_owned),
    };
    let sends = Sends::default();
    gw.change_name(who, change, &sends).await.unwrap();
}

fn everybody_reads() -> Entry {
    entry(Who::Every, Right::Read, FILES)
}

#[tokio::test]
async fn what_is_made_has_its_maker_and_what_it_inherits() {
    let cluster = Cluster::new();
    let lets_through = entry(Who::Every, Right::Pass, BELOW);
    let own = entry(who("bob"), Right::Add, AppliesTo::ITSELF);
    let rights = Kept::stored(vec![everybody_reads(), lets_through.clone(), own]);
    let gw = cluster.live(&rights);
    let [alice, bob] = ["alice", "bob"].map(person);
    let itself = |e: Entry| Entry {
        applies_to: AppliesTo::ITSELF,
        ..e
    };

    let directory = mkdir(&gw, &alice, "d").await.unwrap();
    let through = Entry {
        applies_to: ALL_OF_IT,
        ..lets_through.clone()
    };
    let inherits = vec![made_directory("alice"), everybody_reads(), through];
    assert_eq!(directory, inherits);

    // Bob's own entry, and what Alice's gives her here.
    let of_d = [
        itself(made_directory("alice")),
        itself(everybody_reads()),
        itself(lets_through.clone()),
    ];
    let bobs: Vec<Entry> = [made_file("bob")].into_iter().chain(of_d.clone()).collect();
    assert_eq!(put(&gw, &bob, "d/f").await.unwrap(), bobs);
    let id = write(&gw, &bob, "d/typed", Some("text/plain"))
        .await
        .unwrap();
    assert_eq!(list_of(&gw, "d/typed", Some(id)).await.unwrap(), bobs);

    let first = WriteRequest {
        conditional: Some(WriteConditional::IfNoneMatch),
        ..request(&bob, "d/first", None)
    };
    let id = gw.write(first).await.unwrap().composition_id;
    assert_eq!(list_of(&gw, "d/first", Some(id)).await.unwrap(), bobs);

    let upload = gw.start_multipart(&bob, NS, "d/parts").await.unwrap();
    gw.upload_part(&upload, 1, b"data").await.unwrap();
    let id = gw
        .complete_multipart(&upload, Some("d/parts"))
        .await
        .unwrap();
    assert_eq!(list_of(&gw, "d/parts", Some(id)).await.unwrap(), bobs);

    let node = NodeCreate {
        kind: NodeKind::Symlink("f".into()),
        ..NodeCreate::default()
    };
    gw.create_node(&bob, NS, "d/link", node).await.unwrap();
    assert_eq!(list_of(&gw, "d/link", None).await.unwrap(), bobs);

    // Nobody to give anything to.
    let nobody = Requester::unidentified(TENANT);
    assert_eq!(put(&gw, &nobody, "d/g").await.unwrap(), of_d);
    // Not below `d`, whatever the name looks like.
    let at_root = [
        made_file("bob"),
        itself(everybody_reads()),
        itself(lets_through),
    ];
    assert_eq!(put(&gw, &bob, "dd/f").await.unwrap(), at_root);
}

/// `I-Acc4`: an entry that denies somebody something counts for a request without an
/// identity too, since it could be theirs. The maker's own entry does not.
#[tokio::test]
async fn what_denies_the_maker_something_stays() {
    let cluster = Cluster::new();
    let not_bob = Entry {
        allow: false,
        ..entry(who("bob"), Right::Read, BELOW)
    };
    let anyone = entry(Who::Anyone, Right::Read, BELOW);
    let list = vec![not_bob, anyone, entry(who("bob"), Right::List, BELOW)];
    let gw = cluster.live(&Kept::stored(list));
    let bob = person("bob");
    // Its length stays the same all the way down.
    for name in ["d", "d/d", "d/d/d"] {
        assert_eq!(mkdir(&gw, &bob, name).await.unwrap().len(), 3);
    }
    let list = put(&gw, &bob, "d/d/d/f").await.unwrap();
    let reads = |who: &Requester| list_step_by_step(who, &list);
    assert!(reads(&bob));
    assert!(!reads(&Requester::unidentified(TENANT)));
    assert!(reads(&person("alice")));
}

/// What `list` says about reading the file that has it.
fn list_step_by_step(who: &Requester, list: &[Entry]) -> bool {
    let everybody = [Right::Read, Right::Pass].map(|r| entry(Who::Anyone, r, ALL_OF_IT));
    let namespace = NamespaceRights {
        list: everybody.to_vec(),
        policy: None,
    };
    let place = Place::In {
        list,
        directories: &[],
    };
    granted(who, Right::Read, place, &namespace, "f")
}

/// Otherwise a list would be full after some sixty directories in each other.
#[tokio::test]
async fn who_makes_a_directory_in_their_own_has_one_entry() {
    let cluster = Cluster::new();
    let gw = cluster.live(&Kept::stored(vec![everybody_reads()]));
    let alice = person("alice");
    let once = [made_directory("alice"), everybody_reads()];
    for name in ["a", "a/b", "a/b/c"] {
        assert_eq!(mkdir(&gw, &alice, name).await.unwrap(), once);
    }
    let file = put(&gw, &alice, "a/b/c/f").await.unwrap();
    assert_eq!((file.len(), &file[0]), (2, &made_file("alice")));
}

#[tokio::test]
async fn new_content_leaves_the_list_as_it_is() {
    let cluster = Cluster::new();
    let rights = Kept::stored(vec![everybody_reads()]);
    let gw = cluster.live(&rights);
    let [alice, bob] = ["alice", "bob"].map(person);
    let first = put(&gw, &alice, "f").await.unwrap();
    rights.set(Some((Vec::new(), Source::Stored)));
    assert_eq!(put(&gw, &bob, "f").await.unwrap(), first);
}

/// Bob was judged for writing to a file. If it is gone when the log has his write,
/// he has made one without being asked whether he may, and does not get it.
#[tokio::test]
async fn new_content_of_a_file_that_is_gone_makes_nobody_its_maker() {
    let cluster = Cluster::new();
    let rights = Kept::stored(vec![everybody_reads()]);
    let gw = cluster.live(&rights);
    let behind = cluster.node();
    behind.set_rights_source(Arc::clone(&rights) as _);
    let [alice, bob] = ["alice", "bob"].map(person);
    put(&gw, &alice, "f").await;
    cluster.catch_up(&behind).await;
    remove(&gw, &alice, "f").await;

    let id = write(&behind, &bob, "f", None).await.unwrap();
    let inherited = Entry {
        applies_to: AppliesTo::ITSELF,
        ..everybody_reads()
    };
    assert_eq!(list_of(&gw, "f", Some(id)).await.unwrap(), [inherited]);
}

/// A lock file. The log makes it only where nothing is, so whoever asked has made it,
/// also if the one before went away just after this node looked.
#[tokio::test]
async fn what_is_made_only_where_nothing_is_has_its_maker() {
    let cluster = Cluster::new();
    let rights = Kept::stored(vec![everybody_reads()]);
    let gw = Arc::new(cluster.live(&rights));
    let node = cluster.node();
    node.set_rights_source(Arc::clone(&rights) as _);
    let [alice, bob] = ["alice", "bob"].map(person);
    put(&gw, &alice, "lock").await;
    cluster.catch_up(&node).await;
    let there = Arc::clone(&gw);
    let removed = async move { remove(&there, &alice, "lock").await };
    *rights.meanwhile.lock().unwrap() = Some(Box::pin(removed));

    // As NFS does it.
    let only_new = NodeCreate {
        condition: NameCondition::Absent,
        ..NodeCreate::default()
    };
    let make = node.create_node(&bob, NS, "lock", only_new);
    let follow = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cluster.follow(&node);
    };
    let (id, ()) = tokio::join!(make, follow);
    assert!(rights.meanwhile.lock().unwrap().is_none(), "it was asked");
    let list = list_of(&gw, "lock", Some(id.unwrap())).await.unwrap();
    assert_eq!(list[0], made_file("bob"));
}

/// Somebody who may delete a file and not read it must not get to read it by
/// moving it to where they may.
#[tokio::test]
async fn a_file_from_before_lists_takes_what_it_had_along() {
    let cluster = Cluster::new();
    let gw = cluster.node();
    cluster.follow(&gw);
    let [alice, bob] = ["alice", "bob"].map(person);
    assert_eq!(
        put(&gw, &alice, "old").await,
        None,
        "nothing keeps lists yet"
    );
    let rights = Kept::stored(vec![entry(who("carol"), Right::Read, FILES)]);
    gw.set_rights_source(Arc::clone(&rights) as _);
    mkdir(&gw, &bob, "bobs").await;
    rename(&gw, &bob, "old", "bobs/old").await;
    let carols = entry(who("carol"), Right::Read, AppliesTo::ITSELF);
    let has = list_of(&gw, "bobs/old", None).await.unwrap();
    assert_eq!(has, [carols]);

    // A directory takes along what is for the things below it, too.
    rights.set(None);
    let from_before = cluster.node();
    cluster.follow(&from_before);
    assert_eq!(mkdir(&from_before, &alice, "dir").await, None);
    rights.set(Some((
        vec![entry(who("carol"), Right::Read, BELOW)],
        Source::Stored,
    )));
    list_of(&gw, "dir", None).await;
    rename(&gw, &bob, "dir", "bobs/dir").await;
    let has = list_of(&gw, "bobs/dir", None).await.unwrap();
    assert_eq!(has, [entry(who("carol"), Right::Read, ALL_OF_IT)]);

    // One that has a list keeps it.
    let made = put(&gw, &alice, "new").await.unwrap();
    rights.set(Some((Vec::new(), Source::Stored)));
    rename(&gw, &bob, "new", "bobs/new").await;
    assert_eq!(list_of(&gw, "bobs/new", None).await.unwrap(), made);
}

/// D8: what is open because nobody can be identified is not written down. It would
/// stay open.
#[tokio::test]
async fn without_a_provider_no_list_is_written() {
    let cluster = Cluster::new();
    let anyone = entry(Who::Anyone, Right::Read, ALL_OF_IT);
    let rights = Kept::stored(vec![]);
    rights.set(Some((vec![anyone.clone()], Source::NoProvider)));
    let gw = cluster.live(&rights);
    let nobody = Requester::unidentified(TENANT);
    assert_eq!(mkdir(&gw, &nobody, "d").await, None);
    assert_eq!(put(&gw, &nobody, "f").await, None);
    rename(&gw, &nobody, "f", "d/f").await;
    assert_eq!(list_of(&gw, "d/f", None).await, None);

    // The rights of a cluster for development are copied, as D8 says.
    rights.set(Some((vec![anyone.clone()], Source::Development)));
    let itself = entry(Who::Anyone, Right::Read, AppliesTo::ITSELF);
    assert_eq!(put(&gw, &nobody, "g").await.unwrap(), [itself]);
    // Nobody has any rights: neither has anybody in what is made.
    rights.set(Some((Vec::new(), Source::Nothing)));
    assert_eq!(put(&gw, &nobody, "h").await.unwrap(), []);
}

#[tokio::test]
async fn nothing_is_made_with_a_list_that_is_cut_short() {
    let cluster = Cluster::new();
    let of = |n: u32| entry(who(&format!("p{n}")), Right::Read, FILES);
    let gw = cluster.live(&Kept::stored((0..64).map(of).collect()));
    let refused = write(&gw, &person("alice"), "f", None).await;
    assert!(
        matches!(refused, Err(GatewayError::RightsListFull)),
        "{refused:?}"
    );
    // They are in it already, or need no entry.
    for who in [person("p7"), Requester::unidentified(TENANT)] {
        assert_eq!(put(&gw, &who, "f").await.unwrap().len(), 64);
    }
}

#[tokio::test]
async fn nothing_is_made_when_the_rights_are_not_known() {
    let cluster = Cluster::new();
    let rights = Kept::stored(vec![everybody_reads()]);
    let gw = cluster.live(&rights);
    let alice = person("alice");
    put(&gw, &alice, "old").await;
    rights.set(None);
    let late = |e: &GatewayError| matches!(e, GatewayError::ServiceUnavailable(_));
    assert!(late(&write(&gw, &alice, "f", None).await.unwrap_err()));
    let node = NodeCreate::default();
    assert!(late(
        &gw.create_node(&alice, NS, "f", node).await.unwrap_err()
    ));
    let upload = gw.start_multipart(&alice, NS, "f").await.unwrap();
    gw.upload_part(&upload, 1, b"data").await.unwrap();
    let completed = gw.complete_multipart(&upload, Some("f")).await;
    assert!(late(&completed.unwrap_err()));
    // The upload is still there.
    rights.set(Some((Vec::new(), Source::Stored)));
    let id = gw.complete_multipart(&upload, Some("f")).await.unwrap();
    assert_eq!(
        list_of(&gw, "f", Some(id)).await.unwrap(),
        [made_file("alice")]
    );
}

/// D7: whoever set the namespace's rights had seen a directory that this node has
/// not heard of. A list that is made here would lack what comes from it.
#[tokio::test]
async fn a_node_that_is_behind_makes_nothing() {
    let cluster = Cluster::new();
    let rights = Kept::stored(vec![everybody_reads()]);
    let gw = cluster.live(&rights);
    let [alice, bob] = ["alice", "bob"].map(person);
    let behind = cluster.node();
    behind.set_rights_source(Arc::clone(&rights) as _);
    mkdir(&gw, &alice, "d").await;
    let seen = gw.compositions_handle().applied(SHARD).unwrap();
    *rights.judged_by.lock().unwrap() = JudgedBy::of([(SHARD, seen)]);
    let refused = write(&behind, &bob, "d/f", None).await;
    let late = matches!(refused, Err(GatewayError::ServiceUnavailable(_)));
    assert!(late, "{refused:?}");
    cluster.follow(&behind);
    let list = put(&behind, &bob, "d/f").await.unwrap();
    assert_eq!(
        list.len(),
        3,
        "of Bob, of Alice's directory, and of everybody"
    );
}
