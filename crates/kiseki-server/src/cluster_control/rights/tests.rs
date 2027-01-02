use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

use aws_lc_rs::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use kiseki_common::ids::{SequenceNumber, ShardId};
use kiseki_common::rights::{AppliesTo, Names, Policy, Right, Rights, Statement, Who};
use kiseki_composition::rights::MAX_RECORD_BYTES;
use kiseki_control::idp::kerberos::{Naming, Realm};
use kiseki_control::idp::providers::{MAX_PROVIDERS, MAX_PROVIDER_BYTES};
use kiseki_control::idp::{Provider, PublicKey, SigningKey};
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::tenant_key_cache::TenantKeyMaterial;
use kiseki_keymanager::kerberos::testing;
use tonic::Code;

use super::super::access_keys::tests::{access_keys_from, Roots, OTHER};
use super::super::bootstrap_namespace;
use super::super::commands::NamespaceFidelity;
use super::*;

/// The bootstrap tenant, whose namespace is there without a command.
pub(in crate::cluster_control) const TENANT: OrgId = OrgId(Uuid::from_u128(1));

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
pub(in crate::cluster_control) async fn admin(
    roots: &Arc<Roots>,
    development: Option<OrgId>,
) -> RightsAdmin {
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
    assert_eq!((rights.list, source), (Vec::new(), Source::Nothing));
    // The admin is not shown a list that nobody set.
    let shown = admin.namespace(TENANT, ns).await.unwrap();
    assert_eq!(shown, (None, Source::Nothing));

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
/// set a list for: under `dev` that one is open.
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
    let list_of = || {
        admin
            .kept
            .list_of_an_operators(TENANT, ns, Uuid::new_v4(), None)
    };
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
    assert_eq!(
        admin
            .kept
            .list_of_an_operators(OTHER, ns, Uuid::new_v4(), None)
            .await,
        Ok(None)
    );
}

/// Each with what counts for it. One record that cannot be read must not take the
/// others away from everybody in the tenant.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_leaves_out_what_cannot_be_read() {
    let admin = admin(&Arc::default(), None).await;
    let reads = list(&[Right::Read]);
    make(&admin, "listed", Some(&reads), true).await;
    make(&admin, "spoilt", Some(&reads), false).await;
    make(&admin, "shut", None, true).await;
    create(&admin, TENANT).await;
    let mut names = admin.kept.names(TENANT).await.unwrap();
    names.sort_by(|a, b| a.name.cmp(&b.name));
    let [listed, shut] = &names[..] else {
        panic!("{names:?}");
    };
    assert_eq!(
        (listed.name.as_str(), &listed.rights.list),
        ("listed", &reads)
    );
    assert_eq!((shut.name.as_str(), &shut.rights.list), ("shut", &vec![]));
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
        let refused = admin.policy(TENANT, ns).await.unwrap_err();
        said.push((refused.code(), refused.message().to_owned()));
        let refused = admin.set_policy(TENANT, ns, None, None).await.unwrap_err();
        said.push((refused.code(), refused.message().to_owned()));
        assert!(admin.kept.namespace(TENANT, ns, MAX_AGE).await.is_err());
    }
    assert!(said.iter().all(|one| *one == said[0]), "{said:?}");
    assert_eq!(said[0].0, Code::NotFound);
}

/// A policy that lets `who` read the names that start with `prefix`.
fn policy(who: Who, prefix: &str) -> Policy {
    Policy {
        label: None,
        statements: vec![Statement {
            label: None,
            who: vec![who],
            allow: true,
            rights: Rights::of(&[Right::Read]),
            names: vec![Names::StartingWith(prefix.into())],
        }],
    }
}

/// Whoever changes the list does not lift the policy, nor the other way round (ADR-059 D9).
#[tokio::test(flavor = "multi_thread")]
async fn list_and_policy_are_set_one_without_the_other() {
    let admin = admin(&Arc::default(), None).await;
    let ns = bootstrap_namespace();
    let first = Some(policy(Who::Every, "a/"));
    // It would have to be stored with an empty list, that nobody set.
    let early = admin.set_policy(TENANT, ns, first.clone(), None).await;
    let early = early.unwrap_err();
    assert_eq!(early.code(), Code::FailedPrecondition);
    assert!(early.message().contains("set its list first"), "{early}");
    assert_eq!(admin.policy(TENANT, ns).await.unwrap(), None);

    let reads = list(&[Right::Read]);
    let set = admin.set_namespace(TENANT, ns, reads.clone(), None).await;
    let of_list = set.expect("set");
    let set = admin.set_policy(TENANT, ns, first.clone(), None).await;
    let of_policy = set.expect("set");
    let has = |list, policy| NamespaceRights { list, policy };
    let is = now(&admin.kept, TENANT, ns).await.0;
    assert_eq!(is, has(reads, first.clone()));
    let shown = admin.policy(TENANT, ns).await.unwrap().unwrap();
    assert_eq!((shown.what, shown.change), (first.clone(), of_policy));

    // Whoever saw only the list has not seen the policy.
    let late = admin.set_namespace(TENANT, ns, Vec::new(), Some(of_list));
    assert_eq!(late.await.unwrap_err().code(), Code::FailedPrecondition);
    let late = admin.set_policy(TENANT, ns, None, Some(of_list)).await;
    assert_eq!(late.unwrap_err().code(), Code::FailedPrecondition);
    let lists = list(&[Right::List]);
    let set = admin.set_namespace(TENANT, ns, lists.clone(), Some(of_policy));
    set.await.expect("set");
    let is = now(&admin.kept, TENANT, ns).await.0;
    assert_eq!(is, has(lists.clone(), first));

    let removed = admin.set_policy(TENANT, ns, None, None).await;
    removed.expect("removed");
    assert_eq!(now(&admin.kept, TENANT, ns).await.0, has(lists, None));
}

/// What does not fit is the caller's to change, and nothing of it counts.
#[tokio::test(flavor = "multi_thread")]
async fn a_policy_that_takes_too_much_room_is_refused() {
    let admin = admin(&Arc::default(), None).await;
    let ns = bootstrap_namespace();
    let set = admin.set_namespace(TENANT, ns, Vec::new(), None).await;
    set.expect("set");
    let long = policy(Who::Every, &"a".repeat(MAX_RECORD_BYTES));
    let refused = admin.set_policy(TENANT, ns, Some(long), None).await;
    let refused = refused.unwrap_err();
    assert_eq!(refused.code(), Code::InvalidArgument);
    assert!(refused.message().contains("policy"), "{refused}");
    assert_eq!(now(&admin.kept, TENANT, ns).await.0.policy, None);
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

/// A namespace keeps the list that it is made with, so a copy that counts for reading for a
/// minute more is not enough to make one by.
#[tokio::test(flavor = "multi_thread")]
async fn no_namespace_is_made_by_an_old_copy() {
    let admin = admin(&Arc::default(), Some(TENANT)).await;
    let (kept, who) = (&admin.kept, Requester::unidentified(TENANT));
    let asked = kept.namespace(TENANT, bootstrap_namespace(), MAX_AGE).await;
    assert!(asked.is_ok(), "{asked:?}");
    let store = &admin.store;
    store.raft().shutdown().await.expect("shut down");
    let asked = kept.namespace(TENANT, bootstrap_namespace(), MAX_AGE).await;
    assert!(asked.is_ok(), "{asked:?}");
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
    // Its admin may, and it is shut from its first moment on.
    let admin_there = Requester::tenant_admin(
        OTHER,
        kiseki_common::rights::Identity {
            issuer: "certificate".into(),
            subject: "CN=bob".into(),
            groups: Vec::new().into(),
        },
    );
    let shut = Ok(MayMake::With(Vec::new()));
    assert_eq!(kept.new_namespace(&admin_there).await, shut);
    let theirs = create(&admin, OTHER).await;
    let source = now(kept, OTHER, theirs).await.1;
    assert_eq!(source, Source::Nothing);

    let closed = TenantRights::default();
    let first = admin.set_tenant(TENANT, closed.clone(), None).await;
    let first = first.expect("set");
    assert_eq!(kept.new_namespace(&who).await, Ok(MayMake::No));
    let source = now(kept, TENANT, ns).await.1;
    assert_eq!(source, Source::Nothing);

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
/// anyone may do everything but change rights.
#[tokio::test]
async fn a_server_of_one_node_is_open_to_the_tenant() {
    let ns = bootstrap_namespace();
    let but_rights = Rights::ALL.without(Right::ChangeRights);
    for tenant in [TENANT, OTHER] {
        let now = NothingKept.namespace(tenant, ns, MAX_AGE).await.unwrap();
        let [entry] = now.rights.list.as_slice() else {
            panic!("{now:?}");
        };
        assert!(entry.allow && entry.rights == but_rights);
        assert_eq!(entry.who, Who::Anyone);
        assert!(entry.applies_to.files && entry.applies_to.directories);
        assert_eq!(now.judged_by, JudgedBy::default());
        assert_eq!(now.source, Source::OneNode);
        // Nobody could ever let them: no settings can be kept there.
        let who = Requester::unidentified(tenant);
        assert_eq!(NothingKept.new_namespace(&who).await, Ok(MayMake::Unset));
    }
}

fn provider(issuer: &str) -> Provider {
    let signer = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap();
    let point = signer.public_key().as_ref().to_vec();
    Provider {
        issuer: issuer.into(),
        audience: "kiseki".into(),
        groups_claim: "groups".into(),
        group_prefix: String::new(),
        conditions: Vec::new(),
        naming: Naming::default(),
        keys: vec![SigningKey {
            id: "k1".into(),
            public: PublicKey::P256 { point },
        }],
    }
}

fn enter(issuer: &str) -> Change {
    Change::Enter {
        provider: provider(issuer),
        bring_back: false,
        means_others: false,
    }
}

/// Whatever is allowed fits into the record, so that a key can be taken away and sessions
/// can be ended whatever there is.
#[tokio::test(flavor = "multi_thread")]
async fn the_most_that_a_tenant_can_enter_fits_into_its_record() {
    let mut all = Providers::default();
    for n in 0..MAX_PROVIDERS {
        let issuer = format!("https://p{n}.org");
        let mut most = provider(&issuer);
        let short = |most: &mut Provider, bytes: usize| {
            most.conditions = vec![("c".repeat(bytes / 16), "v".repeat(bytes / 16)); 8];
        };
        let key = most.keys[0].clone();
        most.keys = (0..12)
            .map(|k| SigningKey {
                id: format!("{k:0>200}"),
                ..key.clone()
            })
            .collect();
        let bytes = (0..MAX_PROVIDER_BYTES).rev().find(|bytes| {
            short(&mut most, *bytes);
            all.clone().enter(most.clone(), true, false).is_ok()
        });
        assert!(bytes.is_some_and(|bytes| bytes > 0));
        all.enter(most, true, false).unwrap();
        for k in 0..64 {
            all.take_away(&issuer, &format!("{n}{k:0>250}")).unwrap();
        }
    }
    all.end_sessions(None, u64::MAX).unwrap();
    let admin = admin(&Arc::default(), None).await;
    let key = admin.kept.keys.name_key(TENANT).await.unwrap();
    let change = Uuid::from_u128(5);
    SealedRecord::of_providers(TENANT, &all, change, key.as_ref()).unwrap();
}

/// ADR-059 D2, D8: a tenant is open to nobody by itself, whether or not it has said who
/// tells its people apart.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_is_not_open_with_or_without_a_provider() {
    let admin = admin(&Arc::default(), None).await;
    let ns = bootstrap_namespace();
    assert_eq!(now(&admin.kept, TENANT, ns).await.1, Source::Nothing);
    assert_eq!(admin.providers(TENANT).await.unwrap(), None);

    let issuer = "https://login.example.org";
    // Nothing ends that it never had.
    let end = Change::End { issuer: None };
    let refused = admin.change_providers(TENANT, end, None).await;
    assert_eq!(refused.unwrap_err().code(), Code::NotFound);
    assert_eq!(now(&admin.kept, TENANT, ns).await.1, Source::Nothing);

    let entered = provider(issuer);
    let enter = Change::Enter {
        provider: entered.clone(),
        bring_back: false,
        means_others: false,
    };
    let change = admin.change_providers(TENANT, enter, None);
    let change = change.await.unwrap();
    let set = admin.providers(TENANT).await.unwrap().unwrap();
    assert_eq!(set.change, change);
    assert_eq!(set.what.all()[0].provider, entered);
    assert_eq!(now(&admin.kept, TENANT, ns).await.1, Source::Nothing);
    // What is kept does not say which provider it is (I-Acc8).
    let sealed = admin.store.state().tenant_providers(TENANT).await.unwrap();
    assert!(!serde_json::to_string(&sealed).unwrap().contains("example"));

    let remove = || Change::Remove {
        issuer: issuer.into(),
    };
    admin
        .change_providers(TENANT, remove(), None)
        .await
        .unwrap();
    assert!(admin
        .providers(TENANT)
        .await
        .unwrap()
        .unwrap()
        .what
        .is_empty());
    assert_eq!(now(&admin.kept, TENANT, ns).await.1, Source::Nothing);
    let again = admin.change_providers(TENANT, remove(), None).await;
    assert_eq!(again.unwrap_err().code(), Code::NotFound);
    assert_eq!(admin.providers(OTHER).await.unwrap(), None);
}

/// Nobody undoes a change that they have not seen.
#[tokio::test(flavor = "multi_thread")]
async fn providers_that_somebody_else_changed_are_not_replaced() {
    let admin = admin(&Arc::default(), None).await;
    let enter = enter("https://a.org");
    admin.change_providers(TENANT, enter, None).await.unwrap();
    let key = admin.kept.keys.name_key(TENANT).await.unwrap();
    let sealed = |by| {
        SealedRecord::of_providers(
            TENANT,
            &Providers::default(),
            Uuid::from_u128(by),
            key.as_ref(),
        )
    };
    let late = ControlCommand::SetTenantProviders {
        tenant_id: TENANT,
        replaces: None,
        providers: sealed(5).unwrap(),
    };
    let refused = admin.registry.at_leader("Set", late).await.unwrap_err();
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert_eq!(
        admin
            .providers(TENANT)
            .await
            .unwrap()
            .unwrap()
            .what
            .all()
            .len(),
        1
    );
}

/// `I-Acc8`: another tenant's providers put in this one's place are not read.
#[tokio::test(flavor = "multi_thread")]
async fn providers_of_another_tenant_are_not_read() {
    let admin = admin(&Arc::default(), None).await;
    let key = admin.kept.keys.name_key(TENANT).await.unwrap();
    let of_other = SealedRecord::of_providers(
        OTHER,
        &Providers::default(),
        Uuid::from_u128(5),
        key.as_ref(),
    );
    let cmd = ControlCommand::SetTenantProviders {
        tenant_id: TENANT,
        replaces: None,
        providers: of_other.unwrap(),
    };
    admin.registry.at_leader("Set", cmd).await.unwrap();
    assert!(admin.providers(TENANT).await.is_err());
}

/// The provider of `issuer`, with the realm `EXAMPLE.ORG`.
fn enter_with_realm(issuer: &str) -> Change {
    let mut provider = provider(issuer);
    provider.naming.realm = Some(Realm {
        name: "EXAMPLE.ORG".into(),
        in_subject: false,
        ignores_case: false,
    });
    Change::Enter {
        provider,
        bring_back: false,
        means_others: true,
    }
}

/// ADR-059 D3, step 9: whoever has such a key can be anybody of the realm.
#[tokio::test(flavor = "multi_thread")]
async fn the_keys_of_a_service_are_kept_sealed_and_go_with_the_realm() {
    const ISSUER: &str = "https://a.org";
    let admin = admin(&Arc::default(), None).await;
    let enter = enter_with_realm(ISSUER);
    admin.change_providers(TENANT, enter, None).await.unwrap();
    let service = |name: &str| testing::principal(name, "EXAMPLE.ORG");
    let keys = [
        testing::service_key(&service("nfs/a"), 2, Etype::Aes128Sha256),
        testing::service_key(&service("nfs/b"), 1, Etype::Aes256Sha384),
        testing::service_key(&service("mallory"), 1, Etype::Aes256Sha384),
    ];
    let (new, left_out) = admin.read_keytab(&testing::keytab(&keys)).unwrap();
    assert_eq!(left_out, ["a key that is not of nfs/<name>"]);
    let add = |keys| Change::AddServiceKeys {
        issuer: ISSUER.into(),
        keys,
    };
    let change = admin
        .change_providers(TENANT, add(new), None)
        .await
        .unwrap();
    // It is one change of both.
    let set = admin.providers(TENANT).await.unwrap().unwrap();
    assert_eq!(set.change, change);
    let kept = admin.services(TENANT).await.unwrap();
    let find = |name: &str| kept.values().find(|of| of.name == name).unwrap();
    let a = &find("nfs/a").keys[0];
    assert_eq!((a.version, a.kind), (2, 19));
    assert_eq!(&a.secret.0[..], keys[0].key.bytes());
    assert_eq!(find("nfs/b").keys.len(), 1);
    assert_eq!(kept.len(), 2);

    // Neither names nor keys are to be seen in what is kept, and no other tenant has them.
    let sealed = admin.store.state().tenant_services(TENANT).await;
    for (_, sealed) in &sealed {
        let bytes = postcard::to_stdvec(sealed).unwrap();
        for secret in [
            keys[0].key.bytes(),
            keys[1].key.bytes(),
            b"nfs/",
            b"EXAMPLE",
        ] {
            assert!(!bytes.windows(secret.len()).any(|w| w == secret));
        }
    }
    assert!(admin.services(OTHER).await.unwrap().is_empty());
    let key = admin.kept.keys.name_key(TENANT).await.unwrap();
    let as_other = sealed[0].1.open_service::<Service>(OTHER, key.as_ref());
    assert!(as_other.is_err());

    // One goes, the other stays as it was.
    let take = Change::TakeAwayServiceKeys {
        issuer: ISSUER.into(),
        service: "nfs/a".into(),
        version: None,
    };
    admin.change_providers(TENANT, take, None).await.unwrap();
    let left = admin.store.state().tenant_services(TENANT).await;
    assert_eq!(left.len(), 1);
    assert!(sealed.contains(&left[0]));

    // A change of the provider alone leaves them, and they go with it.
    let end = Change::End {
        issuer: Some(ISSUER.into()),
    };
    admin.change_providers(TENANT, end, None).await.unwrap();
    assert_eq!(admin.store.state().tenant_services(TENANT).await, left);
    let issuer = ISSUER.into();
    let remove = Change::Remove { issuer };
    admin.change_providers(TENANT, remove, None).await.unwrap();
    assert!(admin.services(TENANT).await.unwrap().is_empty());
}

/// Somebody whom the provider would never name so is not entered anywhere. What is there
/// already does not keep the rest from being changed.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_is_entered_otherwise_than_their_provider_names_them() {
    const ISSUER: &str = "https://a.org";
    let admin = admin(&Arc::default(), None).await;
    let ns = bootstrap_namespace();
    let whom = |subject: &str| Who::Identity {
        issuer: ISSUER.into(),
        subject: subject.into(),
    };
    let entries = |names: &[&str]| -> Vec<_> {
        let one = |name: &&str| Entry {
            who: whom(name),
            ..list(&[Right::Read])[0].clone()
        };
        names.iter().map(one).collect()
    };
    let settings = |names: &[&str], new: &[&str]| TenantRights {
        who_makes_namespaces: entries(names)
            .into_iter()
            .map(|entry| Entry {
                rights: Rights::of(&[Right::Add]),
                ..entry
            })
            .collect(),
        new_namespace: entries(new),
    };
    // Before the provider says that it writes everybody in lower case.
    let old = admin.set_namespace(TENANT, ns, entries(&["Old"]), None);
    old.await.unwrap();
    let set = admin.set_policy(TENANT, ns, Some(policy(whom("Old"), "")), None);
    set.await.unwrap();
    let set = admin.set_tenant(TENANT, settings(&["Old"], &["Old"]), None);
    let set = set.await.unwrap();
    let Change::Enter {
        mut provider,
        bring_back,
        means_others,
    } = enter_with_realm(ISSUER)
    else {
        unreachable!()
    };
    provider.naming.realm.as_mut().unwrap().ignores_case = true;
    let enter = Change::Enter {
        provider,
        bring_back,
        means_others,
    };
    admin.change_providers(TENANT, enter, None).await.unwrap();

    let refused = |answer: Result<Uuid, Status>| {
        assert_eq!(answer.unwrap_err().code(), Code::InvalidArgument);
    };
    let list = entries(&["Old", "Alice"]);
    refused(admin.set_namespace(TENANT, ns, list, None).await);
    let one = Some(policy(whom("Alice"), ""));
    refused(admin.set_policy(TENANT, ns, one, None).await);
    for (makers, new) in [(&["Alice"][..], &[][..]), (&[], &["Alice"])] {
        let set = admin.set_tenant(TENANT, settings(makers, new), Some(set));
        refused(set.await);
    }
    // What stays is an entry, not a name: another one with it is a mistake.
    let mut denied = entries(&["Old"]);
    denied[0].allow = false;
    refused(admin.set_namespace(TENANT, ns, denied.clone(), None).await);
    let mut denying = policy(whom("Old"), "");
    denying.statements[0].allow = !denying.statements[0].allow;
    let set_policy = admin.set_policy(TENANT, ns, Some(denying), None);
    refused(set_policy.await);
    for (makers, new) in [(true, false), (false, true)] {
        let mut other = settings(&["Old"], &["Old"]);
        for (changes, list) in [
            (makers, &mut other.who_makes_namespaces),
            (new, &mut other.new_namespace),
        ] {
            list[0].allow = !changes;
        }
        refused(admin.set_tenant(TENANT, other, Some(set)).await);
    }
    // On a node that judges a file's list.
    let ask = |who: Who| {
        let kept = Arc::clone(&admin.kept);
        async move { kept.names_nobody(TENANT, &who).await.unwrap() }
    };
    assert!(ask(whom("Alice")).await && !ask(whom("alice")).await);
    let elsewhere = Who::Identity {
        issuer: "https://b.org".into(),
        subject: "Alice".into(),
    };
    assert!(!ask(elsewhere).await && !ask(Who::Every).await);

    let list = entries(&["Old", "alice"]);
    let seen = admin.policy(TENANT, ns).await.unwrap().unwrap().change;
    let set_list = admin.set_namespace(TENANT, ns, list, Some(seen));
    set_list.await.unwrap();
    let mut both = policy(whom("Old"), "");
    both.statements.extend(policy(whom("alice"), "").statements);
    let set_policy = admin.set_policy(TENANT, ns, Some(both), None);
    set_policy.await.unwrap();
    let new = settings(&["Old", "alice"], &["Old"]);
    admin.set_tenant(TENANT, new, Some(set)).await.unwrap();
}

/// A node that has not seen another change puts neither of the two in place.
#[tokio::test(flavor = "multi_thread")]
async fn services_come_with_their_providers_or_not_at_all() {
    let admin = admin(&Arc::default(), None).await;
    let enter = enter_with_realm("https://a.org");
    let first = admin.change_providers(TENANT, enter, None).await.unwrap();
    let key = admin.kept.keys.name_key(TENANT).await.unwrap();
    let by = Uuid::from_u128(5);
    let providers =
        SealedRecord::of_providers(TENANT, &Providers::default(), by, key.as_ref()).unwrap();
    let service = SealedRecord::of_service(TENANT, &"x", by, key.as_ref()).unwrap();
    let id = Uuid::from_u128(6);
    let with = |replaces| ControlCommand::SetTenantServices {
        tenant_id: TENANT,
        replaces,
        providers: providers.clone(),
        services: vec![(id, Some(service.clone()))],
    };
    let refused = admin.registry.at_leader("Set", with(None)).await;
    assert_eq!(refused.unwrap_err().code(), Code::FailedPrecondition);
    assert_eq!(admin.store.state().tenant_services(TENANT).await.len(), 0);
    let done = admin.registry.at_leader("Set", with(Some(first))).await;
    done.unwrap();
    let there = admin.store.state().tenant_services(TENANT).await;
    assert_eq!(there, [(id, service)]);
}

/// ADR-059 D2: to end something is never refused, also if a service cannot be read.
#[tokio::test(flavor = "multi_thread")]
async fn a_service_that_cannot_be_read_does_not_keep_anything_from_ending() {
    const ISSUER: &str = "https://a.org";
    let admin = admin(&Arc::default(), None).await;
    let enter = enter_with_realm(ISSUER);
    let first = admin.change_providers(TENANT, enter, None).await.unwrap();
    let key = admin.kept.keys.name_key(TENANT).await.unwrap();
    let set = admin.providers(TENANT).await.unwrap().unwrap();
    let by = Uuid::from_u128(5);
    let cmd = ControlCommand::SetTenantServices {
        tenant_id: TENANT,
        replaces: Some(first),
        providers: SealedRecord::of_providers(TENANT, &set.what, by, key.as_ref()).unwrap(),
        services: vec![(
            Uuid::from_u128(6),
            Some(SealedRecord::of_service(TENANT, &(), by, key.as_ref()).unwrap()),
        )],
    };
    admin.registry.at_leader("Set", cmd).await.unwrap();
    assert!(admin.services(TENANT).await.is_err());
    let issuer = || ISSUER.to_owned();
    let id = set.what.all()[0].provider.keys[0].id.clone();
    for change in [
        Change::TakeAway {
            issuer: issuer(),
            key: id,
        },
        Change::End {
            issuer: Some(issuer()),
        },
        Change::End { issuer: None },
    ] {
        admin.change_providers(TENANT, change, None).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_is_no_keytab_is_refused() {
    let admin = admin(&Arc::default(), None).await;
    let user = testing::principal("mallory", "EXAMPLE.ORG");
    let of_a_user = [testing::service_key(&user, 1, Etype::Aes256Sha1)];
    for file in [b"no".to_vec(), testing::keytab(&of_a_user)] {
        let refused = admin.read_keytab(&file).unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument);
    }
    assert_eq!(admin.kind(20), "aes256-cts-hmac-sha384-192");
    assert_eq!(admin.kind(23), "23");
}

/// The tenant's keys. As they are asked for the first time the cluster puts fetched keys in
/// the control plane.
struct FetchedMeanwhile {
    keys: Arc<dyn NameKeySource>,
    by: RightsAdmin,
    fetched: parking_lot::Mutex<Option<Change>>,
}

#[tonic::async_trait]
impl NameKeySource for FetchedMeanwhile {
    async fn name_key(
        &self,
        tenant: OrgId,
    ) -> Result<Arc<dyn kiseki_composition::naming::NameKey>, DeltaCodecError> {
        let fetched = self.fetched.lock().take();
        if let Some(fetched) = fetched {
            let put = self.by.change_providers(tenant, fetched, None).await;
            put.unwrap();
        }
        self.keys.name_key(tenant).await
    }
}

/// Whoever takes a key away without saying what they saw need not do it again because the
/// cluster put fetched keys there at that moment. Whoever does say it has to look again.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_is_taken_away_though_others_were_fetched_meanwhile() {
    const ISSUER: &str = "https://a.org";
    let by = admin(&Arc::default(), None).await;
    let (registry, store) = (Arc::clone(&by.registry), Arc::clone(&by.store));
    let entered = by.change_providers(TENANT, enter(ISSUER), None).await;
    let entered = entered.unwrap();
    let mut keys = provider(ISSUER).keys;
    keys.push(SigningKey {
        id: "k2".into(),
        ..provider(ISSUER).keys.remove(0)
    });
    let issuer = ISSUER.to_owned();
    let fetched = Change::Fetched { issuer, keys };
    let source = Arc::new(FetchedMeanwhile {
        keys: Arc::clone(&by.kept.keys),
        fetched: parking_lot::Mutex::new(Some(fetched.clone())),
        by,
    });
    let copy = Current::watch(Arc::clone(&store));
    let asked = Arc::clone(&source) as _;
    let admin = RightsAdmin {
        registry,
        store,
        kept: Arc::new(KeptRights::new(copy, asked, None)),
        seen: Arc::new(Seen(true)),
    };
    let take = || {
        let (issuer, key) = (ISSUER.to_owned(), "k1".to_owned());
        Change::TakeAway { issuer, key }
    };
    let refused = admin.change_providers(TENANT, take(), Some(entered)).await;
    assert_eq!(refused.unwrap_err().code(), Code::FailedPrecondition);
    let Change::Fetched { issuer, mut keys } = fetched else {
        unreachable!()
    };
    keys[1].id = "k3".into();
    *source.fetched.lock() = Some(Change::Fetched { issuer, keys });
    admin.change_providers(TENANT, take(), None).await.unwrap();
    let left = admin.providers(TENANT).await.unwrap().unwrap().what;
    let left = left.all()[0].provider.keys.iter().map(|key| &key.id);
    assert_eq!(left.collect::<Vec<_>>(), ["k3"]);
}
