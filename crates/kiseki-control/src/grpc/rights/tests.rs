use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Mutex;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::rights::Policy;
use kiseki_proto::v1::control_service_server::ControlService as _;
use tonic::Code;

use super::super::authz::CallerRole;
use super::super::control_service::action_audit_tests::{by, fixture, Trail, TENANT};
use super::*;
use crate::idp::kerberos::{NewKey, Secret, Services};
use crate::idp::providers::{Change, Providers};

const ADMIN: &str = "tenant t admin CN=bob";
const NS: NamespaceId = NamespaceId(Uuid::from_u128(5));

/// Rights as the server has them, for one namespace.
#[derive(Default)]
pub(crate) struct Kept {
    follows: bool,
    list: Mutex<Option<Set<Vec<Entry>>>>,
    policy: Mutex<Option<Policy>>,
    settings: Mutex<Option<Set<TenantRights>>>,
    providers: Mutex<HashMap<OrgId, Set<Providers>>>,
    services: Mutex<Services>,
}

fn replace<T: Clone>(
    kept: &Mutex<Option<Set<T>>>,
    what: T,
    replaces: Option<Uuid>,
) -> Result<Uuid, Status> {
    let mut kept = kept.lock().unwrap();
    if kept.as_ref().map(|set| set.change) != replaces {
        return Err(Status::failed_precondition("another change was first"));
    }
    let change = Uuid::from_u128(replaces.map_or(1, |r| r.as_u128() + 1));
    *kept = Some(Set { what, change });
    Ok(change)
}

fn own(tenant: OrgId, namespace: NamespaceId) -> Result<(), Status> {
    ((tenant, namespace) == (TENANT, NS))
        .then_some(())
        .ok_or_else(|| Status::not_found("the tenant has no such namespace"))
}

#[tonic::async_trait]
impl RightsRegistry for Kept {
    async fn ready(&self) -> Result<(), Status> {
        if self.follows {
            return Err(Status::failed_precondition(crate::access_keys::NOT_LEADER));
        }
        Ok(())
    }
    async fn namespace(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
    ) -> Result<(Option<Set<Vec<Entry>>>, Source), Status> {
        own(tenant, namespace)?;
        let list = self.list.lock().unwrap().clone();
        let source = list.as_ref().map_or(Source::Nothing, |_| Source::Stored);
        Ok((list, source))
    }
    async fn set_namespace(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        list: Vec<Entry>,
        replaces: Option<Uuid>,
    ) -> Result<Uuid, Status> {
        own(tenant, namespace)?;
        replace(&self.list, list, replaces)
    }
    async fn policy(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
    ) -> Result<Option<Set<Option<Policy>>>, Status> {
        own(tenant, namespace)?;
        let change = self.list.lock().unwrap().as_ref().map(|set| set.change);
        let what = self.policy.lock().unwrap().clone();
        Ok(change.map(|change| Set { what, change }))
    }
    async fn set_policy(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        policy: Option<Policy>,
        replaces: Option<Uuid>,
    ) -> Result<Uuid, Status> {
        own(tenant, namespace)?;
        let set = self.list.lock().unwrap().clone().expect("a list");
        let change = replace(&self.list, set.what, Some(replaces.unwrap_or(set.change)))?;
        *self.policy.lock().unwrap() = policy;
        Ok(change)
    }
    async fn tenant(&self, _: OrgId) -> Result<Option<Set<TenantRights>>, Status> {
        Ok(self.settings.lock().unwrap().clone())
    }
    async fn set_tenant(
        &self,
        _: OrgId,
        settings: TenantRights,
        replaces: Option<Uuid>,
    ) -> Result<Uuid, Status> {
        replace(&self.settings, settings, replaces)
    }
    async fn providers(&self, tenant: OrgId) -> Result<Option<Set<Providers>>, Status> {
        Ok(self.providers.lock().unwrap().get(&tenant).cloned())
    }
    async fn change_providers(
        &self,
        tenant: OrgId,
        change: Change,
        seen: Option<Uuid>,
    ) -> Result<Uuid, Status> {
        let mut kept = self.providers.lock().unwrap();
        let set = kept.get(&tenant).cloned();
        let mut services = self.services.lock().unwrap();
        let now = (set, services.clone());
        let made = super::super::providers::make(now.0, now.1, change, seen, 1_800_000_000);
        let what = made?;
        *services = what.1;
        let what = what.0;
        let change = Uuid::new_v4();
        kept.insert(tenant, Set { what, change });
        Ok(change)
    }
    async fn services(&self, _: OrgId) -> Result<Services, Status> {
        Ok(self.services.lock().unwrap().clone())
    }
    /// Each byte is a key of the kind that it says; 23 cannot be used.
    fn read_keytab(&self, file: &[u8]) -> Result<(Vec<NewKey>, Vec<String>), Status> {
        let (left_out, keys): (Vec<u8>, Vec<u8>) = file.iter().partition(|kind| **kind == 23);
        let key = |kind: u8| NewKey {
            service: "nfs/node-1.example.org".into(),
            realm: "EXAMPLE.ORG".into(),
            version: 3,
            kind: kind.into(),
            secret: Secret(vec![kind; 32].into()),
        };
        let left_out = left_out.into_iter().map(|kind| self.kind(kind.into()));
        Ok((keys.into_iter().map(key).collect(), left_out.collect()))
    }
    fn kind(&self, number: u16) -> String {
        format!("kind {number}")
    }
}

fn with(kept: Kept) -> (ControlGrpc, Arc<Trail>, Arc<Kept>) {
    let (svc, trail) = fixture();
    let kept = Arc::new(kept);
    (svc.with_rights(Arc::clone(&kept) as _), trail, kept)
}

fn admin<T>(body: T) -> Request<T> {
    by(CallerRole::Tenant(TENANT), ADMIN, body)
}

fn entry(who: Option<pb::rights_entry::Who>, rights: &[pb::Right]) -> pb::RightsEntry {
    pb::RightsEntry {
        who,
        effect: pb::RightsEffect::Allow.into(),
        rights: rights.iter().map(|r| (*r).into()).collect(),
        itself: true,
        files: true,
        directories: false,
    }
}

fn named(name: &str) -> pb::NamedByIssuer {
    pb::NamedByIssuer {
        issuer: "https://idp.example".into(),
        name: name.into(),
    }
}

fn no_entries() -> pb::RightsList {
    pb::RightsList {
        version: LIST_VERSION,
        entries: Vec::new(),
    }
}

fn makers() -> pb::RightsList {
    let every = pb::rights_entry::Who::Every(true);
    pb::RightsList {
        entries: vec![entry(Some(every), &[pb::Right::Add])],
        ..no_entries()
    }
}

/// One of each kind.
fn some_list() -> pb::RightsList {
    use pb::rights_entry::Who;
    let all = RIGHTS.map(|(right, _)| right);
    let mut denied = entry(Some(Who::Group(named("interns"))), &[pb::Right::Delete]);
    denied.effect = pb::RightsEffect::Deny.into();
    denied.directories = true;
    pb::RightsList {
        version: LIST_VERSION,
        entries: vec![
            denied,
            entry(Some(Who::Identity(named("alice"))), &all),
            entry(Some(Who::Every(true)), &[pb::Right::Read, pb::Right::Pass]),
            entry(Some(Who::Anyone(true)), &[pb::Right::List]),
        ],
    }
}

fn get() -> pb::GetNamespaceRightsRequest {
    pb::GetNamespaceRightsRequest {
        namespace_id: Some(pb::NamespaceId {
            value: NS.0.to_string(),
        }),
    }
}

fn set(list: Option<pb::RightsList>, replaces: &str) -> pb::SetNamespaceRightsRequest {
    pb::SetNamespaceRightsRequest {
        namespace_id: get().namespace_id,
        list,
        replaces: replaces.into(),
    }
}

/// ADR-059 D8, D10: a namespace's list comes back as it was set, and whoever
/// changes it names the change that they have seen.
#[tokio::test]
async fn a_namespaces_list_is_set_in_place_of_the_one_that_was_seen() {
    let (svc, trail, _) = with(Kept::default());
    let none = svc.get_namespace_rights(admin(get())).await.unwrap();
    let mut unset = pb::GetNamespaceRightsResponse::default();
    unset.set_source(pb::RightsSource::Nothing);
    assert_eq!(none.into_inner(), unset);

    let first = svc.set_namespace_rights(admin(set(Some(some_list()), "")));
    let first = first.await.unwrap().into_inner().change;
    let recorded = ControlAuditAction::ChangeRights {
        tenant: TENANT,
        namespace: Some(NS),
    };
    assert_eq!(trail.one(ADMIN), recorded);
    let now = svc.get_namespace_rights(admin(get())).await.unwrap();
    let now = now.into_inner();
    assert_eq!(now.source(), pb::RightsSource::Set);
    assert_eq!((now.list, &now.change), (Some(some_list()), &first));

    // An empty list is one, and not the same as none.
    let empty = no_entries();
    let late = svc.set_namespace_rights(admin(set(Some(empty.clone()), "")));
    assert_eq!(late.await.unwrap_err().code(), Code::FailedPrecondition);
    let next = svc.set_namespace_rights(admin(set(Some(empty.clone()), &first)));
    next.await.unwrap();
    let now = svc.get_namespace_rights(admin(get())).await.unwrap();
    assert_eq!(now.into_inner().list, Some(empty));
}

fn policy_of(bucket: &str) -> pb::GetNamespacePolicyRequest {
    pb::GetNamespacePolicyRequest {
        bucket: bucket.into(),
    }
}

fn set_policy(policy: &str, replaces: &str) -> pb::SetNamespacePolicyRequest {
    use pb::set_namespace_policy_request::What;
    pb::SetNamespacePolicyRequest {
        bucket: NS.0.to_string(),
        what: Some(What::Policy(policy.into())),
        replaces: replaces.into(),
    }
}

/// One statement about everything in [`NS`].
fn statement(effect: &str, principal: &str) -> String {
    let bucket = NS.0;
    format!(
        r#"{{"Effect":"{effect}","Principal":{principal},"Action":"s3:GetObject",
            "Resource":"arn:aws:s3:::{bucket}/*"}}"#
    )
}

fn policy(statements: &[String]) -> String {
    format!(r#"{{"Statement":[{}]}}"#, statements.join(","))
}

const ALICE: &str = r#"{"Kiseki":["identity/https://idp.example#alice"]}"#;

/// ADR-059 D9: a policy comes back as it was understood, leaves the list, and is
/// recorded as a change of rights.
#[tokio::test]
async fn a_policy_is_set_beside_the_list() {
    let (svc, trail, _) = with(Kept::default());
    let ask = || policy_of(&NS.0.to_string());
    let none = svc.get_namespace_policy(admin(ask())).await.unwrap();
    assert_eq!(none.into_inner(), pb::GetNamespacePolicyResponse::default());
    let first = svc.set_namespace_rights(admin(set(Some(some_list()), "")));
    let first = first.await.unwrap().into_inner().change;
    let _ = trail.one(ADMIN);
    let recorded = |remove| ControlAuditAction::ChangePolicy {
        tenant: TENANT,
        namespace: NS,
        remove,
        by: None,
    };

    let text = policy(&[statement("Allow", ALICE)]);
    let next = svc.set_namespace_policy(admin(set_policy(&text, &first)));
    let next = next.await.unwrap().into_inner();
    assert_eq!(trail.one(ADMIN), recorded(false));
    let now = svc.get_namespace_policy(admin(ask())).await.unwrap();
    let now = now.into_inner();
    assert_eq!(now.change, next.change);
    let shown = policy_text::read(&now.policy.unwrap(), &NS.0.to_string());
    assert_eq!(shown, policy_text::read(&text, &NS.0.to_string()));
    let list = svc.get_namespace_rights(admin(get())).await.unwrap();
    assert_eq!(list.into_inner().list, Some(some_list()));

    let late = svc.set_namespace_policy(admin(set_policy(&text, &first)));
    assert_eq!(late.await.unwrap_err().code(), Code::FailedPrecondition);
    trail.seen.lock().unwrap().clear();
    let mut remove = set_policy("", "");
    remove.what = Some(pb::set_namespace_policy_request::What::Remove(true));
    svc.set_namespace_policy(admin(remove)).await.unwrap();
    assert_eq!(trail.one(ADMIN), recorded(true));
    let now = svc.get_namespace_policy(admin(ask())).await.unwrap();
    assert_eq!(now.into_inner().policy, None);
}

/// ADR-059 D9: what is not understood is refused, and whoever wrote it hears why.
#[tokio::test]
async fn a_policy_that_is_not_understood_is_not_set() {
    use pb::set_namespace_policy_request::What;
    let (svc, trail, kept) = with(Kept::default());
    let good = statement("Allow", ALICE);
    let conditional = good.replacen('{', r#"{"Condition":{},"#, 1);
    let ask = set_policy(&policy(&[conditional]), "");
    let refused = svc.set_namespace_policy(admin(ask)).await.unwrap_err();
    assert_eq!(refused.code(), Code::InvalidArgument);
    assert!(refused.message().contains("Condition"), "{refused}");
    // The policy of another bucket.
    let mut elsewhere = set_policy(&policy(&[good]), "");
    elsewhere.bucket = "b".into();
    for ask in [
        elsewhere,
        pb::SetNamespacePolicyRequest {
            what: None,
            ..set_policy("", "")
        },
        pb::SetNamespacePolicyRequest {
            what: Some(What::Remove(false)),
            ..set_policy("", "")
        },
    ] {
        let refused = svc.set_namespace_policy(admin(ask)).await.unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument);
    }
    assert!(trail.seen.lock().unwrap().is_empty());
    assert!(kept.policy.lock().unwrap().is_none());
}

/// ADR-059 D9: that a request without an identity is shut out is not what it would be in AWS.
#[tokio::test]
async fn whoever_sets_a_policy_hears_whom_it_shuts_out() {
    let (svc, _, _) = with(Kept::default());
    let list = svc.set_namespace_rights(admin(set(Some(some_list()), "")));
    list.await.unwrap();
    let allow = |who| statement("Allow", who);
    let deny = statement("Deny", ALICE);
    for (statements, says) in [
        (vec![allow(r#""*""#)], ""),
        (vec![allow(ALICE)], "no statement allows"),
        (vec![allow(r#""*""#), deny], "is denied to them too"),
    ] {
        let set = svc.set_namespace_policy(admin(set_policy(&policy(&statements), "")));
        let note = set.await.unwrap().into_inner().note;
        assert!(note.contains(says), "{note}");
        assert_eq!(note.is_empty(), says.is_empty());
    }
}

/// ADR-059 D5: what is missing or not known could be what denies.
#[tokio::test]
async fn an_entry_that_is_not_understood_is_refused() {
    use pb::rights_entry::Who;
    let (svc, trail, kept) = with(Kept::default());
    let good = || entry(Some(Who::Every(true)), &[pb::Right::Read]);
    let changed = |change: fn(&mut pb::RightsEntry)| {
        let mut entry = good();
        change(&mut entry);
        entry
    };
    let faults = [
        changed(|e| e.who = None),
        changed(|e| e.who = Some(Who::Every(false))),
        changed(|e| e.who = Some(Who::Anyone(false))),
        changed(|e| e.who = Some(Who::Identity(pb::NamedByIssuer::default()))),
        changed(|e| e.effect = 0),
        changed(|e| e.effect = 3),
        changed(|e| e.rights.push(0)),
        changed(|e| e.rights.push(8)),
        changed(|e| e.rights.clear()),
        changed(|e| (e.itself, e.files) = (false, false)),
    ];
    for fault in faults {
        let list = pb::RightsList {
            version: LIST_VERSION,
            entries: vec![good(), fault.clone()],
        };
        let refused = svc.set_namespace_rights(admin(set(Some(list.clone()), "")));
        let refused = refused.await.unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument, "{fault:?}");
        let rights = pb::TenantRights {
            who_makes_namespaces: Some(no_entries()),
            new_namespace: Some(list),
        };
        let refused = svc.set_tenant_rights(admin(pb::SetTenantRightsRequest {
            rights: Some(rights),
            replaces: String::new(),
        }));
        assert_eq!(refused.await.unwrap_err().code(), Code::InvalidArgument);
    }
    let mut later = some_list();
    later.version += 1;
    let unversioned = pb::RightsList::default();
    for ask in [
        set(None, ""),
        set(Some(some_list()), "x"),
        set(Some(later), ""),
        set(Some(unversioned), ""),
    ] {
        let refused = svc.set_namespace_rights(admin(ask)).await.unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument);
    }
    assert!(trail.seen.lock().unwrap().is_empty());
    assert!(kept.list.lock().unwrap().is_none());
}

#[tokio::test]
async fn a_tenants_settings_come_back_as_they_were_set() {
    let (svc, trail, _) = with(Kept::default());
    let rights = pb::TenantRights {
        who_makes_namespaces: Some(makers()),
        new_namespace: Some(no_entries()),
    };
    let ask = |rights: Option<pb::TenantRights>| pb::SetTenantRightsRequest {
        rights,
        replaces: String::new(),
    };
    let set = svc.set_tenant_rights(admin(ask(Some(rights.clone()))));
    let change = set.await.unwrap().into_inner().change;
    let recorded = ControlAuditAction::ChangeRights {
        tenant: TENANT,
        namespace: None,
    };
    assert_eq!(trail.one(ADMIN), recorded);
    let now = svc.get_tenant_rights(admin(pb::GetTenantRightsRequest {}));
    let now = now.await.unwrap().into_inner();
    assert_eq!((now.rights, now.change), (Some(rights.clone()), change));

    let about_reading = pb::TenantRights {
        who_makes_namespaces: Some(some_list()),
        ..rights.clone()
    };
    // Half of it is not taken for an empty half.
    let half = pb::TenantRights {
        new_namespace: None,
        ..rights
    };
    for ask in [ask(None), ask(Some(half)), ask(Some(about_reading))] {
        let refused = svc.set_tenant_rights(admin(ask)).await.unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument);
    }
}

/// I-T4: a cluster admin who could change a list could let itself in.
#[tokio::test]
async fn only_the_tenants_admin_has_to_do_with_rights() {
    let (svc, trail, kept) = with(Kept::default());
    let good = policy(&[statement("Allow", ALICE)]);
    let tenant_set = || pb::SetTenantRightsRequest {
        rights: Some(pb::TenantRights {
            who_makes_namespaces: Some(makers()),
            new_namespace: Some(some_list()),
        }),
        replaces: String::new(),
    };
    for role in [
        CallerRole::ClusterAdmin,
        CallerRole::Sre,
        CallerRole::Unknown,
    ] {
        let refused = [
            svc.get_namespace_rights(by(role, "x", get()))
                .await
                .map(drop),
            svc.set_namespace_rights(by(role, "x", set(Some(some_list()), "")))
                .await
                .map(drop),
            svc.get_namespace_policy(by(role, "x", policy_of("b")))
                .await
                .map(drop),
            svc.set_namespace_policy(by(role, "x", set_policy(&good, "")))
                .await
                .map(drop),
            svc.get_tenant_rights(by(role, "x", pb::GetTenantRightsRequest {}))
                .await
                .map(drop),
            svc.set_tenant_rights(by(role, "x", tenant_set()))
                .await
                .map(drop),
        ];
        for refused in refused {
            assert_eq!(refused.unwrap_err().code(), Code::PermissionDenied);
        }
    }
    let other = CallerRole::Tenant(OrgId(Uuid::from_u128(8)));
    let foreign = svc.set_namespace_rights(by(other, "x", set(Some(some_list()), "")));
    assert_eq!(foreign.await.unwrap_err().code(), Code::NotFound);
    trail.seen.lock().unwrap().clear();
    assert!(kept.list.lock().unwrap().is_none());
}

/// Route (a), and the command goes on to the next server.
#[tokio::test]
async fn rights_that_cannot_be_recorded_are_not_changed() {
    let (svc, trail, kept) = with(Kept::default());
    trail.down.store(true, Ordering::SeqCst);
    let refused = svc.set_namespace_rights(admin(set(Some(some_list()), "")));
    assert_eq!(refused.await.unwrap_err().code(), Code::Unavailable);
    assert!(kept.list.lock().unwrap().is_none());

    let (svc, trail, _) = with(Kept {
        follows: true,
        ..Kept::default()
    });
    let refused = svc.set_namespace_rights(admin(set(Some(some_list()), "")));
    let refused = refused.await.unwrap_err();
    assert_eq!(refused.message(), crate::access_keys::NOT_LEADER);
    assert!(trail.seen.lock().unwrap().is_empty());
    let (svc, _) = fixture();
    let refused = svc.get_namespace_rights(admin(get())).await.unwrap_err();
    assert_eq!(refused.code(), Code::FailedPrecondition);
}
