//! A cluster of gateways on one log, whose namespace has the rights a test gives it.
#![allow(dead_code)] // Each test file uses a part of it

use std::sync::{Arc, Mutex};
use std::time::Duration;

use kiseki_chunk::store::ChunkStore;
use kiseki_chunk::AsyncChunkOps;
use kiseki_common::ids::{CompositionId, NamespaceId, NodeId, OrgId, ShardId};
use kiseki_common::rights::{
    AppliesTo, Entry, Identity, NamespaceRights, Policy, Requester, Right, Rights, Source, Who,
};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::look::Looked;
use kiseki_composition::naming::NameKeySource as _;
use kiseki_composition::node::{NamedChange, NodeCreate, NodeKind};
use kiseki_composition::rights::JudgedBy;
use kiseki_composition::HydratorRegistry;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::rights::{
    MayMake, NamespaceNow, NoIdentity, RightsSource, RightsUnavailable,
};
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::ops::{GatewayOps as _, Sends, WriteRequest, WriteSurface};
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::LogOps;
use kiseki_log::MemShardStore;

use super::hydrate;

pub const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(1));
pub const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));
pub const SHARD: ShardId = ShardId(uuid::Uuid::from_u128(1));

/// The namespace's rights, as the control plane would have them.
#[derive(Default)]
pub struct Kept {
    pub now: Mutex<Option<(Vec<Entry>, Source)>>,
    pub policy: Mutex<Option<Policy>>,
    /// What a copy says that was not confirmed just now, if that is another list.
    pub before: Mutex<Option<Vec<Entry>>>,
    /// Whether there is a control plane that keeps what is set.
    pub keeps: std::sync::atomic::AtomicBool,
    pub judged_by: Mutex<JudgedBy>,
    /// What happens elsewhere while the next one who asks is waiting.
    pub meanwhile: Mutex<Option<Elsewhere>>,
}

pub type Elsewhere = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

impl Kept {
    pub fn stored(list: Vec<Entry>) -> Arc<Self> {
        let kept = Self::default();
        kept.set(Some((list, Source::Stored)));
        Arc::new(kept)
    }

    pub fn set(&self, now: Option<(Vec<Entry>, Source)>) {
        *self.now.lock().unwrap() = now;
    }
}

#[async_trait::async_trait]
impl RightsSource for Kept {
    async fn namespace(
        &self,
        _: OrgId,
        _: NamespaceId,
        within: Duration,
    ) -> Result<NamespaceNow, RightsUnavailable> {
        let meanwhile = self.meanwhile.lock().unwrap().take();
        if let Some(meanwhile) = meanwhile {
            meanwhile.await;
        }
        let now = self.now.lock().unwrap().clone();
        let (mut list, source) = now.ok_or(RightsUnavailable)?;
        if let Some(before) = self.before.lock().unwrap().clone() {
            if !within.is_zero() {
                list = before;
            }
        }
        Ok(NamespaceNow {
            rights: NamespaceRights {
                list,
                policy: self.policy.lock().unwrap().clone(),
            },
            source,
            judged_by: self.judged_by.lock().unwrap().clone(),
        })
    }

    /// The provider writes everybody in lower case. Of `later` this cannot be told now.
    async fn names_nobody(&self, _: OrgId, who: &Who) -> Result<bool, RightsUnavailable> {
        if matches!(who, Who::Identity { subject, .. } if subject == "later") {
            return Err(RightsUnavailable);
        }
        let upper = |name: &str| name.bytes().any(|b| b.is_ascii_uppercase());
        Ok(matches!(who, Who::Identity { subject, .. } if upper(subject)))
    }

    fn keeps_names(&self) -> bool {
        self.keeps.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// `person:<name>` shows [`person`]. `later` cannot be judged now.
    async fn identity(&self, _: OrgId, token: &str) -> Result<Identity, NoIdentity> {
        if token == "later" {
            return Err(NoIdentity::Unavailable);
        }
        let name = token.strip_prefix("person:");
        let name = name.ok_or_else(|| NoIdentity::Refused("made up".into()))?;
        Ok(person(name).identity().unwrap().clone())
    }

    async fn new_namespace(&self, _: &Requester) -> Result<MayMake, RightsUnavailable> {
        Err(RightsUnavailable)
    }
}

/// One log, and chunks that all of its nodes reach.
pub struct Cluster {
    pub log: Arc<MemShardStore>,
    pub chunks: Arc<dyn AsyncChunkOps>,
}

impl Cluster {
    pub fn new() -> Self {
        let log = Arc::new(MemShardStore::new());
        log.create_shard(SHARD, TENANT, NodeId(1), ShardConfig::default());
        let chunks = kiseki_chunk::arc_async(ChunkStore::new());
        Self { log, chunks }
    }

    /// A node that applies nothing until it is told to follow.
    pub fn node(&self) -> InMemoryGateway {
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

    pub fn follow(&self, gw: &InMemoryGateway) {
        HydratorRegistry::new(gw.compositions_handle(), Arc::clone(&self.log) as _, None)
            .with_name_keys(hydrate::tenant_keys())
            .register(SHARD);
    }

    /// Apply what the log has now, and no more.
    pub async fn catch_up(&self, gw: &InMemoryGateway) {
        let store = gw.compositions_handle();
        let mut hydrator = kiseki_composition::CompositionHydrator::new(store, SHARD)
            .with_name_keys(hydrate::tenant_keys());
        while hydrator.poll(self.log.as_ref()).await > 0 {}
    }

    /// A node that follows the log and goes by `rights`.
    pub fn live(&self, rights: &Arc<Kept>) -> InMemoryGateway {
        let gw = self.node();
        self.follow(&gw);
        gw.set_rights_source(Arc::clone(rights) as _);
        gw
    }
}

pub fn person(name: &str) -> Requester {
    let identity = Identity {
        issuer: "https://login.example".into(),
        subject: name.into(),
        groups: Vec::new().into(),
    };
    Requester::identified(TENANT, identity)
}

pub fn who(name: &str) -> Who {
    Who::Identity {
        issuer: "https://login.example".into(),
        subject: name.into(),
    }
}

pub fn anybody_does_everything() -> Entry {
    Entry {
        rights: Rights::ALL,
        ..entry(Who::Anyone, Right::Read, ALL_OF_IT)
    }
}

pub fn entry(who: Who, right: Right, applies_to: AppliesTo) -> Entry {
    Entry {
        who,
        allow: true,
        rights: Rights::of(&[right]),
        applies_to,
    }
}

/// What lets somebody make and rename things in the namespace. It is not handed down.
pub fn makes(name: &str) -> Entry {
    Entry {
        rights: Rights::of(&[Right::Pass, Right::Add]),
        ..entry(who(name), Right::Add, AppliesTo::ITSELF)
    }
}

pub const FILES: AppliesTo = AppliesTo {
    itself: false,
    files: true,
    directories: false,
};
pub const BELOW: AppliesTo = AppliesTo {
    directories: true,
    ..FILES
};
pub const ALL_OF_IT: AppliesTo = AppliesTo {
    itself: true,
    ..BELOW
};

/// The list that the row of `name` has, once this node has applied `id`.
pub async fn list_of(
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

pub async fn write(
    gw: &InMemoryGateway,
    who: &Requester,
    name: &str,
    content_type: Option<&str>,
) -> Result<CompositionId, GatewayError> {
    let written = gw.write(request(who, name, content_type));
    written.await.map(|w| w.composition_id)
}

pub fn request(who: &Requester, name: &str, content_type: Option<&str>) -> WriteRequest {
    WriteRequest {
        who: who.clone(),
        namespace_id: NS,
        data: b"data".to_vec(),
        name: Some(name.to_owned()),
        conditional: None,
        workflow_ref: None,
        idempotency_key: None,
        comp_id_override: None,
        tier: None,
        surface: WriteSurface::S3,
        continues: None,
        content_type: content_type.map(str::to_owned),
    }
}

/// A PUT, and the list that its row has.
pub async fn put(gw: &InMemoryGateway, who: &Requester, name: &str) -> Option<Vec<Entry>> {
    let id = write(gw, who, name, None).await.unwrap();
    list_of(gw, name, Some(id)).await
}

pub async fn mkdir(gw: &InMemoryGateway, who: &Requester, name: &str) -> Option<Vec<Entry>> {
    let node = NodeCreate {
        kind: NodeKind::Directory,
        ..NodeCreate::default()
    };
    gw.create_node(who, NS, name, node).await.unwrap();
    list_of(gw, name, None).await
}

pub async fn rename(gw: &InMemoryGateway, who: &Requester, from: &str, to: &str) {
    change(gw, who, from, Some(to)).await;
}

pub async fn remove(gw: &InMemoryGateway, who: &Requester, name: &str) {
    change(gw, who, name, None).await;
}

pub async fn change(gw: &InMemoryGateway, who: &Requester, from: &str, to: Option<&str>) {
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
