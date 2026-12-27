use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

use kiseki_common::ids::{SequenceNumber, ShardId};
use kiseki_common::rights::{AppliesTo, Policy, Right, Rights, Who};
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::tenant_key_cache::TenantKeyMaterial;
use tonic::Code;

use super::super::access_keys::tests::{access_keys_from, Roots, OTHER};
use super::super::bootstrap_namespace;
use super::super::commands::NamespaceFidelity;
use super::*;

/// The bootstrap tenant, whose namespace is there without a command.
const TENANT: OrgId = OrgId(Uuid::from_u128(1));

pub(crate) fn sealed_settings(tenant: OrgId) -> SealedRecord {
    let key = TenantKeyMaterial::new(BTreeMap::from([(1, [1; 32])]), [2; 32]).unwrap();
    let settings = TenantRights::default();
    SealedRecord::of_tenant(tenant, &settings, Uuid::from_u128(9), &key).unwrap()
}

fn list(rights: &[Right]) -> Vec<Entry> {
    vec![Entry {
        who: Who::Group {
            issuer: "https://idp.example".into(),
            name: "readers".into(),
        },
        allow: true,
        rights: Rights::of(rights),
        applies_to: AppliesTo::ITSELF,
    }]
}

/// Rights over a real control-plane group of one node.
async fn admin(roots: &Arc<Roots>, development: Option<OrgId>) -> RightsAdmin {
    let made = access_keys_from(Arc::clone(roots)).await;
    let copy = Current::watch(Arc::clone(&made.store));
    let keys = Arc::clone(&made.tenant_keys) as _;
    RightsAdmin {
        registry: made.registry,
        store: made.store,
        kept: Arc::new(KeptRights::new(copy, keys, development)),
        seen: Arc::new(Seen(true)),
    }
}

/// The logs as they are now, or `false`: this node cannot tell.
struct Seen(bool);

fn seen() -> JudgedBy {
    JudgedBy::of([(ShardId(Uuid::from_u128(4)), SequenceNumber(9))])
}

#[tonic::async_trait]
impl SeenNow for Seen {
    async fn seen_now(&self, _: OrgId, _: NamespaceId) -> Result<JudgedBy, GatewayError> {
        let unsure = || GatewayError::ServiceUnavailable("no leader".into());
        self.0.then(seen).ok_or_else(unsure)
    }
}

/// What counts, and where it is from.
async fn now(kept: &KeptRights, tenant: OrgId, ns: NamespaceId) -> (NamespaceRights, Source) {
    let now = kept.namespace(tenant, ns, MAX_AGE).await.unwrap();
    (now.rights, now.source)
}

async fn create(admin: &RightsAdmin, tenant: OrgId) -> NamespaceId {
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

/// ADR-059 D8: what the tenant's admin sets is what the gateway reads, and one
/// that has another version in mind changes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_list_counts_as_soon_as_it_is_set() {
    let admin = admin(&Arc::default(), None).await;
    let ns = create(&admin, TENANT).await;
    let kept = &admin.kept;
    let (rights, source) = now(kept, TENANT, ns).await;
    assert_eq!(source, Source::NoProvider);
    assert_eq!(rights.list.len(), 1);
    // The admin is not shown a list that nobody set.
    let shown = admin.namespace(TENANT, ns).await.unwrap();
    assert_eq!(shown, (None, Source::NoProvider));

    let reads = list(&[Right::Read]);
    let set = admin.set_namespace(TENANT, ns, reads.clone(), None).await;
    let first = set.expect("set");
    let (rights, source) = now(kept, TENANT, ns).await;
    assert_eq!((&rights.list, source), (&reads, Source::Stored));
    let shown = admin.namespace(TENANT, ns).await.unwrap().0;
    let (what, change) = (reads.clone(), first);
    assert_eq!(shown, Some(Set { what, change }));

    let none = admin.set_namespace(TENANT, ns, Vec::new(), None).await;
    assert_eq!(none.unwrap_err().code(), Code::FailedPrecondition);
    let (rights, _) = now(kept, TENANT, ns).await;
    assert_eq!(rights.list, reads);
    let none = admin.set_namespace(TENANT, ns, Vec::new(), Some(first));
    none.await.expect("set");
    let (rights, source) = now(kept, TENANT, ns).await;
    assert_eq!((rights.list, source), (Vec::new(), Source::Stored));
}

/// A namespace that a requester calls `name`. If it is not `whole`, its list is one that
/// was sealed for another.
async fn make(admin: &RightsAdmin, name: &str, list: Option<&[Entry]>, whole: bool) -> NamespaceId {
    let ns = NamespaceId(Uuid::new_v4());
    let sealed_for = if whole { ns } else { bootstrap_namespace() };
    let key = admin.kept.keys.name_key(TENANT).await.unwrap();
    let (key, change) = (key.as_ref(), Uuid::new_v4());
    let sealed = |list: &[Entry]| {
        let (list, policy) = (list.to_vec(), None);
        let rights = NamespaceRights { list, policy };
        SealedRecord::of_namespace(sealed_for, &rights, &JudgedBy::default(), change, key).unwrap()
    };
    let cmd = ControlCommand::MakeNamespace {
        namespace_id: ns.0.to_string(),
        tenant_id: TENANT,
        shards: Vec::new(),
        fidelity: NamespaceFidelity::default(),
        rights: list.map(sealed),
        name: Some(SealedRecord::of_name(ns, name, change, key).unwrap()),
    };
    admin.registry.create_namespace(cmd).await.expect("made");
    ns
}

/// @lemma I-Acc3. "Nobody" is a list: the namespace is shut, and not as one that nobody
/// set a list for, which is open to the whole tenant.
#[tokio::test(flavor = "multi_thread")]
async fn a_namespace_that_is_made_shut_is_shut() {
    let admin = admin(&Arc::default(), None).await;
    let shut = make(&admin, "shut", Some(&[]), true).await;
    let (rights, source) = now(&admin.kept, TENANT, shut).await;
    assert_eq!((rights.list, source), (Vec::new(), Source::Stored));
}

/// @lemma I-Acc3. What an operator makes for a tenant is no way round its settings.
#[tokio::test(flavor = "multi_thread")]
async fn an_operators_namespace_has_what_the_tenant_gives_a_new_one() {
    let roots = Arc::default();
    let admin = admin(&roots, None).await;
    let ns = NamespaceId(Uuid::new_v4());
    let list_of = || admin.kept.list_of_an_operators(TENANT, ns);
    assert_eq!(list_of().await, Ok(None), "nobody set anything");
    for new_namespace in [Vec::new(), list(&[Right::Read])] {
        let settings = TenantRights {
            who_makes_namespaces: Vec::new(),
            new_namespace: new_namespace.clone(),
        };
        let replaces = admin.tenant(TENANT).await.unwrap().map(|set| set.change);
        admin.set_tenant(TENANT, settings, replaces).await.unwrap();
        let sealed = list_of().await.unwrap().expect("a list");
        let set = admin.kept.set_for(TENANT, ns, Some(&sealed)).await;
        assert_eq!(set.unwrap().unwrap().what.0.list, new_namespace);
    }
    assert_eq!(admin.kept.list_of_an_operators(OTHER, ns).await, Ok(None));
}

/// Each with what counts for it. One record that cannot be read must not take the
/// others away from everybody in the tenant.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_leaves_out_what_cannot_be_read() {
    let admin = admin(&Arc::default(), None).await;
    let reads = list(&[Right::Read]);
    make(&admin, "listed", Some(&reads), true).await;
    make(&admin, "spoilt", Some(&reads), false).await;
    make(&admin, "open", None, true).await;
    create(&admin, TENANT).await;
    let mut names = admin.kept.names(TENANT).await.unwrap();
    names.sort_by(|a, b| a.name.cmp(&b.name));
    let [listed, open] = &names[..] else {
        panic!("{names:?}");
    };
    assert_eq!(
        (listed.name.as_str(), &listed.rights.list),
        ("listed", &reads)
    );
    assert_eq!(open.name, "open");
    assert_eq!(open.rights.list[0].who, Who::Anyone);
    assert_eq!(admin.kept.names(OTHER).await, Ok(Vec::new()));
}

/// ADR-059 D7: whoever cleans a file and then opens the namespace had seen the
/// clean one, and a node that has the old one yet must not show it.
#[tokio::test(flavor = "multi_thread")]
async fn a_list_says_what_its_maker_had_seen() {
    let mut admin = admin(&Arc::default(), None).await;
    let ns = bootstrap_namespace();
    let unset = admin.kept.namespace(TENANT, ns, MAX_AGE).await.unwrap();
    assert_eq!(unset.judged_by, JudgedBy::default());
    let reads = || list(&[Right::Read]);
    let set = admin.set_namespace(TENANT, ns, reads(), None).await;
    let first = set.expect("set");
    assert_eq!(
        admin
            .kept
            .namespace(TENANT, ns, MAX_AGE)
            .await
            .unwrap()
            .judged_by,
        seen()
    );

    admin.seen = Arc::new(Seen(false));
    let set = admin.set_namespace(TENANT, ns, Vec::new(), Some(first));
    assert_eq!(set.await.unwrap_err().code(), Code::Unavailable);
    assert_eq!(now(&admin.kept, TENANT, ns).await.0.list, reads());
}

/// A tenant's namespaces are nothing to another (I-T1).
#[tokio::test(flavor = "multi_thread")]
async fn another_tenants_namespace_has_no_rights_to_ask_for() {
    let admin = admin(&Arc::default(), None).await;
    let foreign = create(&admin, OTHER).await;
    let nowhere = NamespaceId(Uuid::from_u128(77));
    let mut said = Vec::new();
    for ns in [foreign, nowhere] {
        let refused = admin.namespace(TENANT, ns).await.unwrap_err();
        said.push((refused.code(), refused.message().to_owned()));
        let refused = admin.set_namespace(TENANT, ns, Vec::new(), None).await;
        let refused = refused.unwrap_err();
        said.push((refused.code(), refused.message().to_owned()));
        assert!(admin.kept.namespace(TENANT, ns, MAX_AGE).await.is_err());
    }
    assert!(said.iter().all(|one| *one == said[0]), "{said:?}");
    assert_eq!(said[0].0, Code::NotFound);
}

/// Whoever changes the list does not lift the policy (ADR-059 D9).
#[tokio::test(flavor = "multi_thread")]
async fn a_new_list_leaves_the_policy() {
    let admin = admin(&Arc::default(), None).await;
    let ns = bootstrap_namespace();
    let policy = Some(Policy::default());
    let rights = NamespaceRights {
        list: Vec::new(),
        policy: policy.clone(),
    };
    let key = admin.kept.keys.name_key(TENANT).await.unwrap();
    let change = Uuid::from_u128(5);
    let cmd = ControlCommand::SetNamespaceRights {
        tenant_id: TENANT,
        namespace_id: ns,
        replaces: None,
        rights: SealedRecord::of_namespace(ns, &rights, &seen(), change, key.as_ref()).unwrap(),
    };
    admin.registry.at_leader("Set", cmd).await.unwrap();
    let reads = list(&[Right::Read]);
    let set = admin.set_namespace(TENANT, ns, reads.clone(), Some(change));
    set.await.expect("set");
    let (now, _) = now(&admin.kept, TENANT, ns).await;
    assert_eq!(
        now,
        NamespaceRights {
            list: reads,
            policy
        }
    );
}

/// ADR-059 D7: what cannot be read is not taken for nothing, and neither is what
/// may be too old.
#[tokio::test(flavor = "multi_thread")]
async fn rights_that_cannot_be_read_are_not_guessed() {
    let admin = admin(&Arc::default(), Some(TENANT)).await;
    let (of_other, change) = (NamespaceId(Uuid::from_u128(8)), Uuid::from_u128(5));
    let open = NamespaceRights {
        list: list(&[Right::Read]),
        policy: None,
    };
    let key = admin.kept.keys.name_key(TENANT).await.unwrap();
    // The record of another namespace in the place of this one's.
    let ns = bootstrap_namespace();
    let cmd = ControlCommand::SetNamespaceRights {
        tenant_id: TENANT,
        namespace_id: ns,
        replaces: None,
        rights: SealedRecord::of_namespace(of_other, &open, &seen(), change, key.as_ref()).unwrap(),
    };
    admin.registry.at_leader("Set", cmd).await.unwrap();
    assert!(admin.kept.namespace(TENANT, ns, MAX_AGE).await.is_err());
    // Nor is it replaced by somebody who does not see that there is one.
    let set = admin.set_namespace(TENANT, ns, Vec::new(), None).await;
    assert_eq!(set.unwrap_err().code(), Code::FailedPrecondition);

    let cmd = ControlCommand::SetTenantRights {
        tenant_id: TENANT,
        replaces: None,
        rights: sealed_settings(OTHER),
    };
    admin.registry.at_leader("Set", cmd).await.unwrap();
    let who = Requester::unidentified(TENANT);
    assert_eq!(admin.kept.new_namespace(&who).await, Err(RightsUnavailable));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_cut_off_knows_no_rights() {
    let admin = admin(&Arc::default(), Some(TENANT)).await;
    let store = &admin.store;
    store.raft().shutdown().await.expect("shut down");
    // As a node that starts and does not reach the others.
    let copy = Current::watch(Arc::clone(store));
    let kept = KeptRights::new(copy, Arc::clone(&admin.kept.keys), Some(TENANT));
    let asked = kept.namespace(TENANT, bootstrap_namespace(), MAX_AGE).await;
    assert_eq!(asked, Err(RightsUnavailable));
    let who = Requester::unidentified(TENANT);
    assert_eq!(kept.new_namespace(&who).await, Err(RightsUnavailable));
}

/// I-K15: without its key there is nothing to be read.
#[tokio::test(flavor = "multi_thread")]
async fn a_shredded_tenant_has_no_rights() {
    let roots = Arc::new(Roots::default());
    roots.shredded.store(true, Ordering::SeqCst);
    let admin = admin(&roots, None).await;
    let set = admin
        .set_tenant(TENANT, TenantRights::default(), None)
        .await;
    assert_eq!(set.unwrap_err().code(), Code::FailedPrecondition);
    let ns = bootstrap_namespace();
    let set = admin.set_namespace(TENANT, ns, Vec::new(), None).await;
    assert_eq!(set.unwrap_err().code(), Code::FailedPrecondition);
}

/// ADR-059 D8: who may make a namespace, and what it gets.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenants_settings_say_who_makes_namespaces() {
    let admin = admin(&Arc::default(), Some(TENANT)).await;
    let who = Requester::unidentified(TENANT);
    let ns = bootstrap_namespace();
    let kept = &admin.kept;
    // For development everybody may, until somebody makes settings.
    assert_eq!(kept.new_namespace(&who).await, Ok(MayMake::Unset));
    let source = now(kept, TENANT, ns).await.1;
    assert_eq!(source, Source::Development);
    let other = Requester::unidentified(OTHER);
    assert_eq!(kept.new_namespace(&other).await, Ok(MayMake::No));
    // Its admin may, and a list would shut out everybody who has no identity.
    let admin_there = Requester::tenant_admin(
        OTHER,
        kiseki_common::rights::Identity {
            issuer: "certificate".into(),
            subject: "CN=bob".into(),
            groups: Vec::new(),
        },
    );
    assert_eq!(kept.new_namespace(&admin_there).await, Ok(MayMake::Unset));
    let theirs = create(&admin, OTHER).await;
    let source = now(kept, OTHER, theirs).await.1;
    assert_eq!(source, Source::NoProvider);

    let closed = TenantRights::default();
    let first = admin.set_tenant(TENANT, closed.clone(), None).await;
    let first = first.expect("set");
    assert_eq!(kept.new_namespace(&who).await, Ok(MayMake::No));
    let source = now(kept, TENANT, ns).await.1;
    assert_eq!(source, Source::NoProvider);

    let mut makes = list(&[Right::Add]);
    makes[0].who = Who::Anyone;
    let open = TenantRights {
        who_makes_namespaces: makes,
        new_namespace: list(&[Right::Read]),
    };
    let late = admin.set_tenant(TENANT, open.clone(), None).await;
    assert_eq!(late.unwrap_err().code(), Code::FailedPrecondition);
    let set = admin.set_tenant(TENANT, open.clone(), Some(first)).await;
    let change = set.expect("set");
    let given = kept.new_namespace(&who).await;
    assert_eq!(given, Ok(MayMake::With(open.new_namespace.clone())));
    let shown = admin.tenant(TENANT).await.unwrap();
    assert_eq!(shown, Some(Set { what: open, change }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_that_is_too_long_is_refused() {
    let admin = admin(&Arc::default(), None).await;
    let long = vec![list(&[Right::Read]).remove(0); 65];
    let set = admin.set_namespace(TENANT, bootstrap_namespace(), long.clone(), None);
    assert_eq!(set.await.unwrap_err().code(), Code::InvalidArgument);
    for (who_makes_namespaces, new_namespace) in [(long.clone(), Vec::new()), (Vec::new(), long)] {
        let settings = TenantRights {
            who_makes_namespaces,
            new_namespace,
        };
        let set = admin.set_tenant(TENANT, settings, None).await;
        assert_eq!(set.unwrap_err().code(), Code::InvalidArgument);
    }
    assert_eq!(admin.tenant(TENANT).await.unwrap(), None);
}

/// Whatever is made gets what the bucket's list has for it, and its maker's entry.
#[tokio::test(flavor = "multi_thread")]
async fn a_list_that_leaves_no_room_for_a_maker_is_refused() {
    let admin = admin(&Arc::default(), None).await;
    let entry = |n: usize, applies_to: AppliesTo, longer: usize| Entry {
        who: Who::Group {
            issuer: "https://idp.example".into(),
            name: format!("{n}{}", "x".repeat(longer)),
        },
        applies_to,
        ..list(&[Right::Read]).remove(0)
    };
    let below = AppliesTo {
        files: true,
        ..AppliesTo::ITSELF
    };
    let of = |n: usize, applies_to, longer| (0..n).map(|n| entry(n, applies_to, longer)).collect();
    // Entries for the bucket alone go to nobody. A new bucket has its maker's too.
    for (list, fits, fits_new) in [
        (of(62, below, 0), true, true),
        (of(63, below, 0), true, false),
        (of(64, below, 0), false, false),
        (of(63, AppliesTo::ITSELF, 0), true, true),
        (of(64, AppliesTo::ITSELF, 0), true, false),
        (of(40, below, 170), false, false),
        (of(40, AppliesTo::ITSELF, 170), true, false),
    ] {
        let list: Vec<Entry> = list;
        assert!(sized(&list).is_ok(), "it is not too long itself");
        let settings = TenantRights {
            who_makes_namespaces: Vec::new(),
            new_namespace: list.clone(),
        };
        let replaces = admin.tenant(TENANT).await.unwrap().map(|set| set.change);
        let new = admin.set_tenant(TENANT, settings, replaces).await;
        assert_eq!(
            new.map_err(|e| e.code()).is_ok(),
            fits_new,
            "{}",
            list.len()
        );
        assert_eq!(leaves_room(&list).is_ok(), fits);
    }
    let set = admin.set_namespace(TENANT, bootstrap_namespace(), of(64, below, 0), None);
    assert_eq!(set.await.unwrap_err().code(), Code::InvalidArgument);
}

/// ADR-059 D8 on a server of one node: nobody of a tenant can be identified there, so
/// anyone may do everything but change rights. Only the tenant for development makes
/// namespaces.
#[tokio::test]
async fn a_server_of_one_node_has_the_rights_of_a_tenant_without_a_provider() {
    let ns = bootstrap_namespace();
    let rights = NothingKept { development: None };
    let own = NothingKept {
        development: Some(TENANT),
    };
    let anyone = |now: NamespaceNow, rights: Rights| {
        let [entry] = now.rights.list.as_slice() else {
            panic!("{now:?}");
        };
        assert!(entry.allow && entry.rights == rights);
        assert_eq!(entry.who, Who::Anyone);
        assert!(entry.applies_to.files && entry.applies_to.directories);
        assert_eq!(now.judged_by, JudgedBy::default());
        now.source
    };
    let but_rights = Rights::ALL.without(Right::ChangeRights);
    let now = rights.namespace(TENANT, ns, MAX_AGE).await.unwrap();
    assert_eq!(anyone(now, but_rights), Source::NoProvider);
    let now = own.namespace(OTHER, ns, MAX_AGE).await.unwrap();
    assert_eq!(anyone(now, but_rights), Source::NoProvider);
    let now = own.namespace(TENANT, ns, MAX_AGE).await.unwrap();
    assert_eq!(anyone(now, Rights::ALL), Source::Development);

    let [who, other] = [TENANT, OTHER].map(Requester::unidentified);
    // Nobody could ever let them: no settings can be kept there.
    for (of, who) in [(&rights, &who), (&own, &who), (&own, &other)] {
        assert_eq!(of.new_namespace(who).await, Ok(MayMake::Unset));
    }
}
