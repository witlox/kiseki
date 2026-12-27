//! @lemma I-Acc2, I-Acc3, I-Acc5. Who may make a namespace, which list it has from the
//! start, who may know that it is there, and who may remove it. ADR-059 D6, D8.
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;

#[path = "common/lists.rs"]
mod lists;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::rights::{
    AppliesTo, Entry, NamespaceRights, Requester, Right, Rights, Source, Who,
};
use kiseki_composition::rights::JudgedBy;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::rights::{
    MayMake, NamedNamespace, NamespaceNow, RightsSource, RightsUnavailable,
};
use kiseki_gateway::mem_gateway::{InMemoryGateway, NamespaceProvisioner, NewNamespace};
use kiseki_gateway::ops::GatewayOps as _;
use lists::{entry, person, who, ALL_OF_IT, FILES, TENANT};

const NEW: NamespaceId = NamespaceId(uuid::Uuid::from_u128(77));

/// A tenant's settings and namespaces, and what was made of them.
struct Kept {
    may: Mutex<Result<MayMake, RightsUnavailable>>,
    lists: Mutex<HashMap<NamespaceId, Vec<Entry>>>,
    names: Mutex<Option<Vec<NamedNamespace>>>,
    made: Mutex<Vec<NewNamespace>>,
}

#[async_trait::async_trait]
impl RightsSource for Kept {
    async fn namespace(
        &self,
        _: OrgId,
        id: NamespaceId,
        _: Duration,
    ) -> Result<NamespaceNow, RightsUnavailable> {
        let list = self.lists.lock().unwrap().get(&id).cloned();
        Ok(NamespaceNow {
            rights: NamespaceRights {
                list: list.ok_or(RightsUnavailable)?,
                policy: None,
            },
            source: Source::Stored,
            judged_by: JudgedBy::default(),
        })
    }

    async fn new_namespace(&self, _: &Requester) -> Result<MayMake, RightsUnavailable> {
        self.may.lock().unwrap().clone()
    }

    fn keeps_names(&self) -> bool {
        self.names.lock().unwrap().is_some()
    }

    async fn names(&self, _: OrgId) -> Result<Vec<NamedNamespace>, RightsUnavailable> {
        self.names.lock().unwrap().clone().ok_or(RightsUnavailable)
    }
}

#[async_trait::async_trait]
impl NamespaceProvisioner for Kept {
    async fn provision(&self, new: &NewNamespace) -> Result<(), GatewayError> {
        self.made.lock().unwrap().push(new.clone());
        Ok(())
    }
}

fn gateway(may: Result<MayMake, RightsUnavailable>) -> (InMemoryGateway, Arc<Kept>) {
    let kept = Arc::new(Kept {
        may: Mutex::new(may),
        lists: Mutex::default(),
        names: Mutex::default(),
        made: Mutex::default(),
    });
    let gw = lists::Cluster::new().node();
    gw.set_rights_source(Arc::clone(&kept) as _);
    gw.set_namespace_provisioner(Arc::clone(&kept) as _);
    (gw, kept)
}

fn admin() -> Requester {
    let identity = person("admin").identity().unwrap().clone();
    Requester::tenant_admin(TENANT, identity)
}

fn nobody() -> Requester {
    Requester::unidentified(TENANT)
}

/// The list of what `requester` makes when a new namespace gets `beside`.
async fn list_made(requester: &Requester, may: MayMake) -> Option<Vec<Entry>> {
    let (gw, kept) = gateway(Ok(may));
    gw.make_namespace(requester, NEW, "trials").await.unwrap();
    let mut made = kept.made.lock().unwrap().clone();
    let made = made.pop().unwrap();
    assert_eq!((made.id, made.tenant), (NEW, TENANT));
    assert_eq!(made.name, "trials");
    made.list
}

#[tokio::test]
async fn whoever_may_not_make_a_namespace_makes_none() {
    let (gw, kept) = gateway(Ok(MayMake::No));
    let refused = gw.make_namespace(&person("eve"), NEW, "trials").await;
    assert!(matches!(refused, Err(GatewayError::AccessDenied)));
    // They are not told whether there is one.
    let refused = gw.make_namespace(&person("eve"), lists::NS, "there").await;
    assert!(matches!(refused, Err(GatewayError::AccessDenied)));

    *kept.may.lock().unwrap() = Err(RightsUnavailable);
    let unsure = gw.make_namespace(&person("alice"), NEW, "trials").await;
    assert!(matches!(unsure, Err(GatewayError::ServiceUnavailable(_))));
    assert!(kept.made.lock().unwrap().is_empty());
    assert!(gw.compositions_handle().namespace(NEW).is_none());
}

/// The maker's entry, and then what the tenant's settings say, as they say it.
#[tokio::test]
async fn a_namespace_is_its_makers_from_the_start() {
    let beside = vec![entry(who("bob"), Right::Read, FILES)];
    let with = |beside: &[Entry]| MayMake::With(beside.to_vec());
    let all = Entry {
        rights: Rights::ALL,
        ..entry(who("alice"), Right::Read, ALL_OF_IT)
    };
    let list = list_made(&person("alice"), with(&beside)).await.unwrap();
    assert_eq!(list, [all.clone(), beside[0].clone()]);
    let list = list_made(&person("alice"), with(&[])).await.unwrap();
    assert_eq!(list, [all]);
    // The admin makes it by office and gets nothing in it (I-Acc10).
    let list = list_made(&admin(), with(&beside)).await;
    assert_eq!(list, Some(beside));
    // "Nobody" is what the settings say, and it stays that when the maker has no
    // entry: without a list the namespace would be open to the whole tenant.
    assert_eq!(list_made(&nobody(), with(&[])).await, Some(Vec::new()));
    assert_eq!(list_made(&admin(), with(&[])).await, Some(Vec::new()));
    assert_eq!(list_made(&person("alice"), MayMake::Unset).await, None);
}

#[tokio::test]
async fn a_list_that_leaves_no_room_makes_no_namespace() {
    let long = |i: usize| entry(who(&format!("p{i}")), Right::Read, ALL_OF_IT);
    let beside: Vec<Entry> = (0..63).map(long).collect();
    let (gw, kept) = gateway(Ok(MayMake::With(beside)));
    let refused = gw.make_namespace(&person("alice"), NEW, "trials").await;
    assert!(matches!(refused, Err(GatewayError::RightsListFull)));
    assert!(kept.made.lock().unwrap().is_empty());
}

/// Also by its own maker: the list is the first one's.
#[tokio::test]
async fn a_namespace_is_made_once() {
    let (gw, kept) = gateway(Ok(MayMake::With(Vec::new())));
    let (alice, bob) = (person("alice"), person("bob"));
    gw.make_namespace(&alice, NEW, "trials").await.unwrap();
    for who in [&bob, &alice] {
        let taken = gw.make_namespace(who, NEW, "trials").await;
        assert!(matches!(taken, Err(GatewayError::PreconditionFailed(_))));
    }
    assert_eq!(kept.made.lock().unwrap().len(), 1);
}

fn see(kept: &Kept, id: NamespaceId, list: Vec<Entry>) {
    kept.lists.lock().unwrap().insert(id, list);
}

fn missing(answer: &Result<(), GatewayError>) {
    assert!(
        matches!(answer, Err(GatewayError::NamespaceNotFound(_))),
        "{answer:?}"
    );
}

fn denied(answer: &Result<(), GatewayError>) {
    assert!(
        matches!(answer, Err(GatewayError::AccessDenied)),
        "{answer:?}"
    );
}

#[tokio::test]
async fn a_namespace_is_shown_to_whoever_may_know_of_it() {
    let (gw, kept) = gateway(Ok(MayMake::No));
    see(
        &kept,
        lists::NS,
        vec![entry(who("bob"), Right::Read, FILES)],
    );
    // Whoever has an identity may know, without any right in it.
    for who in [person("eve"), admin()] {
        gw.see_namespace(&who, lists::NS).await.unwrap();
    }
    // That it is there is no secret in its tenant (I-Acc5).
    denied(&gw.see_namespace(&nobody(), lists::NS).await);
    missing(&gw.see_namespace(&person("eve"), NEW).await);
    let stranger = Requester::unidentified(OrgId(uuid::Uuid::from_u128(8)));
    missing(&gw.see_namespace(&stranger, lists::NS).await);

    let anyone = entry(Who::Anyone, Right::Pass, AppliesTo::ITSELF);
    see(&kept, lists::NS, vec![anyone]);
    gw.see_namespace(&nobody(), lists::NS).await.unwrap();
    // One that nobody can tell the list of is not said to be missing.
    kept.lists.lock().unwrap().clear();
    let unsure = gw.see_namespace(&nobody(), lists::NS).await;
    assert!(matches!(unsure, Err(GatewayError::ServiceUnavailable(_))));
}

#[tokio::test]
async fn a_listing_has_the_namespaces_that_one_may_know_of() {
    let (gw, kept) = gateway(Ok(MayMake::No));
    let anyone = entry(Who::Anyone, Right::Pass, AppliesTo::ITSELF);
    let names = [("open", vec![anyone]), ("closed", Vec::new())];
    let names = names.map(|(name, list)| NamedNamespace {
        name: name.to_owned(),
        rights: NamespaceRights { list, policy: None },
    });
    *kept.names.lock().unwrap() = Some(names.into());
    let all = gw.namespace_names(&person("eve")).await.unwrap();
    assert_eq!(all, ["closed", "open"]);
    assert_eq!(gw.namespace_names(&nobody()).await.unwrap(), ["open"]);
}

/// I-L7: where something keeps the names sealed, this process has none in clear.
#[tokio::test]
async fn a_node_keeps_no_name_that_the_control_plane_has() {
    let (gw, kept) = gateway(Ok(MayMake::Unset));
    let anyone = entry(Who::Anyone, Right::Pass, AppliesTo::ITSELF);
    see(&kept, NEW, vec![anyone]);
    *kept.names.lock().unwrap() = Some(Vec::new());
    gw.make_namespace(&nobody(), NEW, "trials").await.unwrap();
    *kept.names.lock().unwrap() = None;
    let here = gw.namespace_names(&nobody()).await.unwrap();
    assert!(here.is_empty(), "{here:?}");
}

/// Where nothing keeps the names there are those of this process, each tenant's own.
#[tokio::test]
async fn a_server_of_one_node_lists_what_it_saw_made() {
    let (gw, kept) = gateway(Ok(MayMake::Unset));
    let anyone = entry(Who::Anyone, Right::Pass, AppliesTo::ITSELF);
    see(&kept, NEW, vec![anyone]);
    gw.make_namespace(&nobody(), NEW, "trials").await.unwrap();
    assert_eq!(gw.namespace_names(&nobody()).await.unwrap(), ["trials"]);
    let stranger = Requester::unidentified(OrgId(uuid::Uuid::from_u128(8)));
    let none = gw.namespace_names(&stranger).await.unwrap();
    assert!(none.is_empty(), "{none:?}");
}

#[tokio::test]
async fn nobody_removes_a_namespace_without_the_right_to() {
    let (gw, kept) = gateway(Ok(MayMake::No));
    let of_it = |who| entry(who, Right::Delete, AppliesTo::ITSELF);
    let below = entry(who("carol"), Right::Delete, FILES);
    see(&kept, lists::NS, vec![of_it(who("alice")), below]);
    for who in [nobody(), person("bob"), person("carol"), admin()] {
        denied(&gw.remove_namespace(&who, lists::NS).await);
    }
    // It is not done, so nobody is told that it is.
    let answer = gw.remove_namespace(&person("alice"), lists::NS).await;
    assert!(matches!(
        answer,
        Err(GatewayError::OperationNotSupported(_))
    ));
}
