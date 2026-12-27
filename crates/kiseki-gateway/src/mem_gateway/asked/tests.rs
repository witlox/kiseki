use kiseki_common::rights::{AppliesTo, Entry, NamespaceRights, Right, Rights, Source, Who};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::{CompositionOps as _, CompositionStore};
use kiseki_composition::namespace::NamespaceSizeBandPools;
use kiseki_composition::rights::JudgedBy;
use kiseki_crypto::keys::SystemMasterKey;

use super::super::rights::{MayMake, RightsSource, RightsUnavailable};
use super::*;

const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(1));
const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));

/// Anyone may read everything.
struct Open;

#[async_trait::async_trait]
impl RightsSource for Open {
    async fn namespace(
        &self,
        _: OrgId,
        _: NamespaceId,
        _: Duration,
    ) -> Result<NamespaceNow, RightsUnavailable> {
        let all = Entry {
            who: Who::Anyone,
            allow: true,
            rights: Rights::of(&[Right::Read, Right::Pass]),
            applies_to: AppliesTo {
                files: true,
                ..AppliesTo::ITSELF
            },
        };
        Ok(NamespaceNow {
            rights: NamespaceRights {
                list: vec![all],
                policy: None,
            },
            source: Source::Stored,
            judged_by: JudgedBy::default(),
        })
    }

    async fn new_namespace(&self, _: &Requester) -> Result<MayMake, RightsUnavailable> {
        Err(RightsUnavailable)
    }
}

/// D7: an object can be renamed after its name was looked up, and another one take the
/// name. What may be done with that one says nothing of the first.
#[tokio::test]
async fn a_name_that_leads_elsewhere_now_says_nothing_of_the_object() {
    let store = CompositionStore::new();
    store.add_namespace(Namespace {
        id: NS,
        tenant_id: TENANT,
        shard_id: ShardId(uuid::Uuid::from_u128(1)),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });
    let chunks = kiseki_chunk::arc_async(kiseki_chunk::store::ChunkStore::new());
    let master = SystemMasterKey::new([0; 32], KeyEpoch(1));
    let gw = InMemoryGateway::new(store, chunks, master);
    gw.set_rights_source(Arc::new(Open));
    let who = Requester::unidentified(TENANT);
    let counts = gw.what_counts(TENANT, NS).await.unwrap().unwrap();
    let store = gw.compositions_handle();
    let first = store.create(NS, Vec::new(), 0).unwrap();
    let second = store.create(NS, Vec::new(), 0).unwrap();
    store
        .bind_name(NS, "f", second, counts.key.as_ref())
        .unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    let look = gw.look(&counts, "f", until).await.unwrap();
    let says = |id| says_of(id, &who, &counts, &look, Wants::Read);
    assert_eq!(says(second), Some(Verdict::Yes));
    assert_eq!(says(first), None);
    let none = gw.look(&counts, "g", until).await.unwrap();
    assert_eq!(says_of(first, &who, &counts, &none, Wants::Read), None);

    // The time in which the store is recent enough is up.
    let late = gw.look(&counts, "f", Instant::now()).await;
    assert!(matches!(late, Err(GatewayError::ServiceUnavailable(_))));
    let late = gw.may(&who, NS, second, Wants::Read, Instant::now()).await;
    assert!(matches!(late, Err(GatewayError::ServiceUnavailable(_))));
}
