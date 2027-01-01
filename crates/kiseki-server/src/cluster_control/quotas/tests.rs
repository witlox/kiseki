use kiseki_common::ids::NamespaceId;
use openraft::storage::RaftStateMachine as _;
use openraft::RaftSnapshotBuilder as _;
use tonic::Code;

use kiseki_gateway::rates::{Ops, RateSource as _};

use super::super::access_keys::tests::{access_keys_from, OTHER, TENANT};
use super::super::commands::{NamespaceFidelity, RetentionHoldRecord, RetentionHoldScope};
use super::super::state_machine::{bootstrap_namespace, ControlStateMachine};
use super::*;
use std::sync::atomic::Ordering;

async fn admin() -> QuotaAdmin {
    let made = access_keys_from(Arc::default()).await;
    QuotaAdmin {
        registry: made.registry,
        store: made.store,
        compositions: Arc::new(CompositionStore::new()),
        elsewhere: None,
    }
}

async fn create(admin: &QuotaAdmin, tenant: OrgId) -> NamespaceId {
    let ns = NamespaceId(Uuid::new_v4());
    let cmd = ControlCommand::CreateNamespace {
        namespace_id: ns.0.to_string(),
        tenant_id: tenant,
        shards: Vec::new(),
        fidelity: NamespaceFidelity::default(),
    };
    admin.registry.create_namespace(cmd).await.expect("created");
    ns
}

async fn hold(admin: &QuotaAdmin, id: &str, scope: RetentionHoldScope) {
    let cmd = ControlCommand::SetRetentionHold {
        hold_id: id.into(),
        record: RetentionHoldRecord {
            scope,
            reason: "litigation".into(),
            at_ms: 1,
            ttl_seconds: 0,
        },
    };
    let set = admin.registry.at_leader("SetRetentionHold", cmd).await;
    set.expect("held");
}

fn capacity(bytes: u64) -> Change {
    Change {
        capacity: Some(bytes),
        ..Change::default()
    }
}

fn of(capacity: u64) -> Limits {
    Limits {
        capacity,
        ..Limits::default()
    }
}

/// `I-T2`: the lower of what the cluster's admin and the tenant's allow is what the gateway goes
/// by, for that tenant only, also on a node that takes a snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn the_lower_limit_is_what_the_gateway_goes_by() {
    let admin = admin().await;
    let ns = create(&admin, TENANT).await;
    create(&admin, OTHER).await;
    let state = admin.store.state();
    // Until then a node of the version before can read the snapshots.
    let taken = state.clone().build_snapshot().await.unwrap();
    let taken = String::from_utf8(taken.snapshot.into_inner()).unwrap();
    assert!(!taken.contains("quotas"), "{taken}");
    for (whose, bytes, holds) in [
        (Whose::Ceiling(TENANT), 100, Some(100)),
        (Whose::Tenant(TENANT), 60, Some(60)),
        // Lowered later, below what the tenant has set.
        (Whose::Ceiling(TENANT), 50, Some(50)),
        (Whose::Ceiling(TENANT), 0, Some(60)),
        (Whose::Tenant(TENANT), 0, None),
        (Whose::Ceiling(TENANT), 70, Some(70)),
    ] {
        admin.set(whose, capacity(bytes)).await.expect("set");
        assert_eq!(admin.limits(whose).await.unwrap(), of(bytes));
        let terms = state.capacity_of(TENANT).await;
        assert_eq!(terms.map(|t| t.limit), holds, "{whose:?} {bytes}");
        assert_eq!(state.capacity_of(OTHER).await, None);
    }
    assert_eq!(admin.ceilings().await.unwrap(), [(TENANT, of(70))]);

    // Also if it went by something else until then.
    let mut other = ControlStateMachine::new();
    let before = state.clone().build_snapshot().await.unwrap();
    let before = other.install_snapshot(&before.meta, before.snapshot).await;
    before.expect("installed");
    let terms = other.capacity_of(TENANT).await;
    assert_eq!(terms.map(|t| t.limit), Some(70));
    let lower = Whose::Ceiling(TENANT);
    admin.set(lower, capacity(65)).await.expect("set");
    let taken = state.clone().build_snapshot().await.unwrap();
    let installed = other.install_snapshot(&taken.meta, taken.snapshot).await;
    installed.expect("installed");
    let terms = other.capacity_of(TENANT).await.expect("after a snapshot");
    assert_eq!(terms.limit, 65);
    assert_eq!(terms.namespaces.len(), 1);
    assert_eq!(terms.namespaces[0].namespace, ns);
}

/// Of each number the lower one, by itself. 0 is no limit.
#[tokio::test(flavor = "multi_thread")]
async fn the_edges_go_by_the_lower_rates() {
    let admin = admin().await;
    let state = admin.store.state();
    let rates = |data, metadata| Change {
        data_ops: Some(data),
        metadata_ops: Some(metadata),
        ..Change::default()
    };
    let ops = |data, metadata| Some(Ops { data, metadata });
    admin
        .set(Whose::Tenant(TENANT), capacity(5))
        .await
        .expect("set");
    assert_eq!(state.rates_of(TENANT).await, None, "it has another quota");
    for (whose, change, holds) in [
        (Whose::Ceiling(TENANT), rates(0, 9), ops(0, 9)),
        (Whose::Ceiling(TENANT), rates(9, 0), ops(9, 0)),
        (Whose::Tenant(TENANT), rates(4, 7), ops(4, 7)),
        (Whose::Ceiling(TENANT), rates(3, 8), ops(3, 7)),
    ] {
        admin.set(whose, change).await.expect("set");
        assert_eq!(state.rates_of(TENANT).await, holds, "{whose:?} {change:?}");
        assert_eq!(state.rates_of(OTHER).await, None);
    }
    // A node that has just started may lack what was set since: it holds nobody up.
    let copy = Current::unconfirmed(Arc::clone(&admin.store));
    let source = crate::quota_counts::ByTheControlPlane(Arc::clone(&copy));
    assert_eq!(source.limits(TENANT).await, None);
    copy.confirm_now().await.expect("confirmed");
    assert_eq!(source.limits(TENANT).await, ops(3, 7));
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_allows_more_than_what_holds_above() {
    let admin = admin().await;
    let ns = create(&admin, TENANT).await;
    let own = Whose::Tenant(TENANT);
    let bucket = Whose::Namespace(TENANT, ns);
    admin.set(own, capacity(200)).await.expect("no ceiling yet");
    admin
        .set(Whose::Ceiling(TENANT), capacity(100))
        .await
        .expect("a ceiling is not refused for what is below it");
    for (whose, bytes, taken) in [
        (own, 101, false),
        (own, 80, true),
        (bucket, 81, false),
        (bucket, 80, true),
        (bucket, 0, true),
    ] {
        let set = admin.set(whose, capacity(bytes)).await;
        assert_eq!(set.is_ok(), taken, "{whose:?} {bytes}");
        if let Err(refused) = set {
            assert_eq!(refused.code(), Code::FailedPrecondition, "{refused}");
            assert!(refused.message().contains("more than"), "{refused}");
        }
    }
    let cluster = Whose::Ceiling(OrgId::CLUSTER);
    assert!(admin.set(cluster, capacity(1)).await.is_err());
}

/// `I-T1`.
#[tokio::test(flavor = "multi_thread")]
async fn another_tenants_namespace_is_as_one_that_is_not_there() {
    let admin = admin().await;
    let theirs = create(&admin, OTHER).await;
    for ns in [theirs, NamespaceId(Uuid::from_u128(77))] {
        let whose = Whose::Namespace(TENANT, ns);
        let refused = [
            admin.set(whose, capacity(1)).await.unwrap_err(),
            admin.limits(whose).await.unwrap_err(),
        ];
        for refused in refused {
            assert_eq!(refused.code(), Code::FailedPrecondition);
            assert!(refused.message().contains(NOT_THERE), "{refused}");
        }
    }
    assert_eq!(admin.store.state().capacity_of(OTHER).await, None);
}

/// What other nodes have of uploads in one namespace.
struct Elsewhere(NamespaceId, std::sync::atomic::AtomicU64);
#[async_trait::async_trait]
impl PartsElsewhere for Elsewhere {
    fn parts(&self) -> std::collections::HashMap<NamespaceId, u64> {
        [(self.0, self.1.load(Ordering::SeqCst))].into()
    }
    async fn ask(&self) {
        self.1.store(3, Ordering::SeqCst);
    }
}

/// A limit on one namespace alone bounds, and what is replaced in one that is held is told apart.
#[tokio::test(flavor = "multi_thread")]
async fn each_namespace_has_its_limit_and_its_hold() {
    let admin = admin().await;
    let (a, b) = (create(&admin, TENANT).await, create(&admin, TENANT).await);
    let theirs = create(&admin, OTHER).await;
    let whose = Whose::Namespace(TENANT, a);
    admin.set(whose, capacity(5)).await.expect("set");
    let state = admin.store.state();
    let look = || async {
        let terms = state.capacity_of(TENANT).await.expect("bounded");
        assert_eq!((terms.limit, terms.namespaces.len()), (0, 2));
        let of = |ns| {
            let found = terms.namespaces.iter().find(|n| n.namespace == ns);
            found.map(|n| (n.limit, n.held)).expect("listed")
        };
        (of(a), of(b))
    };
    assert_eq!(look().await, ((5, false), (0, false)));
    let held = |ns: NamespaceId| RetentionHoldScope::Namespace(ns.0.to_string());
    hold(&admin, "h0", held(theirs)).await;
    hold(&admin, "h1", RetentionHoldScope::Org(OTHER)).await;
    assert_eq!(look().await, ((5, false), (0, false)));
    hold(&admin, "h2", held(b)).await;
    assert_eq!(look().await, ((5, false), (0, true)));
    hold(&admin, "h3", RetentionHoldScope::Org(TENANT)).await;
    assert_eq!(look().await, ((5, true), (0, true)));

    // Its own, and what other nodes have.
    let part = admin.compositions.rooms().for_parts(TENANT, a);
    part.set(4);
    let admin = QuotaAdmin {
        elsewhere: Some(Arc::new(Elsewhere(a, 0.into()))),
        ..admin
    };
    let usage = admin.usage(TENANT).await.unwrap();
    let uploads = |ns| {
        let mut all = usage.namespaces.iter();
        all.find(|of| of.namespace == ns).map(|of| of.uploads)
    };
    assert_eq!((uploads(a), uploads(b)), (Some(7), Some(0)));
    assert!(usage.namespaces.iter().all(|of| of.held));
    let mut limits: Vec<_> = usage.namespaces.iter().map(|of| of.limit).collect();
    limits.sort_unstable();
    assert_eq!(limits, [0, 5]);
}

/// The first namespace is nobody's creation, and counts all the same.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_namespace_counts() {
    let admin = admin().await;
    let tenant = OrgId(Uuid::from_u128(1));
    let ceiling = Whose::Ceiling(tenant);
    admin.set(ceiling, capacity(5)).await.expect("set");
    let terms = admin.store.state().capacity_of(tenant).await.unwrap();
    let there: Vec<_> = terms.namespaces.iter().map(|n| n.namespace).collect();
    assert_eq!(there, [bootstrap_namespace()]);
}

/// A copy that is old decides, and one that was never confirmed does not: it can lack what was set
/// long ago.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_that_was_never_confirmed_does_not_say() {
    let admin = admin().await;
    let ceiling = Whose::Ceiling(TENANT);
    admin.set(ceiling, capacity(5)).await.expect("set");
    let copy = Current::unconfirmed(Arc::clone(&admin.store));
    assert!(capacity_of(&copy, TENANT).await.is_err());
    copy.confirm_now().await.expect("confirmed");
    let terms = capacity_of(&copy, TENANT).await.unwrap();
    assert_eq!(terms.map(|t| t.limit), Some(5));
}

/// ADR-010 T6: where HIPAA applies nothing that is replaced gives its room back, by the
/// namespace's own tag or by the tenant's.
#[tokio::test(flavor = "multi_thread")]
async fn a_hipaa_tag_holds_what_is_replaced() {
    use kiseki_composition::namespace::ComplianceTag::{Gdpr, Hipaa};
    let admin = admin().await;
    admin
        .set(Whose::Tenant(TENANT), capacity(5))
        .await
        .expect("set");
    let mut made = Vec::new();
    for tag in [Gdpr, Hipaa] {
        let ns = NamespaceId(Uuid::new_v4());
        let cmd = ControlCommand::CreateNamespace {
            namespace_id: ns.0.to_string(),
            tenant_id: TENANT,
            shards: Vec::new(),
            fidelity: NamespaceFidelity {
                compliance_tags: vec![tag],
                ..NamespaceFidelity::default()
            },
        };
        admin.registry.create_namespace(cmd).await.expect("created");
        made.push(ns);
    }
    let held = || async {
        let terms = admin.store.state().capacity_of(TENANT).await;
        let all = terms.expect("bounded").namespaces.clone();
        let of = |ns| all.iter().find(|n| n.namespace == ns).map(|n| n.held);
        [of(made[0]), of(made[1])]
    };
    assert_eq!(held().await, [Some(false), Some(true)]);
    let tags = ControlCommand::RecordTenantTags {
        tenant_id: TENANT,
        tags: vec![Hipaa],
    };
    (admin.registry.at_leader("RecordTenantTags", tags).await).expect("recorded");
    assert_eq!(held().await, [Some(true), Some(true)]);
}
