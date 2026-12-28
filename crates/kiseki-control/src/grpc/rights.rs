//! `ControlService`'s calls for the rights inside a tenant (ADR-059 D8).

use std::sync::Arc;

use kiseki_common::ids::NamespaceId;
use kiseki_common::rights::{
    entry_fault, maker_fault, AppliesTo, Entry, Right, Rights, Source, TenantRights, Who,
};
use kiseki_proto::v1 as pb;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use super::authz::require_tenant_admin;
use super::control_service::{asked_namespace, control_actor, ControlGrpc};
use crate::control_audit::{audited, ControlAuditAction};
use crate::policy_text;
use crate::rights::{RightsRegistry, Set};

const RIGHTS: [(pb::Right, Right); 7] = [
    (pb::Right::Read, Right::Read),
    (pb::Right::Write, Right::Write),
    (pb::Right::Delete, Right::Delete),
    (pb::Right::List, Right::List),
    (pb::Right::Add, Right::Add),
    (pb::Right::Pass, Right::Pass),
    (pb::Right::ChangeRights, Right::ChangeRights),
];

/// The version of `RightsList` that says all there is to say. A field that a later
/// one adds comes with a higher number, or whoever does not know it would pass it
/// over: protobuf does not tell.
pub const LIST_VERSION: u32 = 1;

/// What is missing or not known is refused and never passed over.
fn asked_entry(entry: pb::RightsEntry) -> Result<Entry, &'static str> {
    use pb::rights_entry::Who as Asked;
    let who = match entry.who {
        Some(Asked::Identity(pb::NamedByIssuer { issuer, name })) => Who::Identity {
            issuer,
            subject: name,
        },
        Some(Asked::Group(pb::NamedByIssuer { issuer, name })) => Who::Group { issuer, name },
        Some(Asked::Every(true)) => Who::Every,
        Some(Asked::Anyone(true)) => Who::Anyone,
        _ => return Err("an entry does not say whom it is for"),
    };
    let allow = match pb::RightsEffect::try_from(entry.effect) {
        Ok(pb::RightsEffect::Allow) => true,
        Ok(pb::RightsEffect::Deny) => false,
        _ => return Err("an entry says neither that it allows nor that it denies"),
    };
    let right = |asked: i32| {
        let known = RIGHTS.iter().find(|(right, _)| *right as i32 == asked);
        known.map(|(_, right)| *right)
    };
    let rights: Option<Vec<Right>> = entry.rights.into_iter().map(right).collect();
    let entry = Entry {
        who,
        allow,
        rights: Rights::of(&rights.ok_or("an entry names a right that is not known here")?),
        applies_to: AppliesTo {
            itself: entry.itself,
            files: entry.files,
            directories: entry.directories,
        },
    };
    Ok(entry)
}

/// A list as a request has it. `fault` says what is wrong with an entry.
///
/// # Errors
/// `INVALID_ARGUMENT`: what is missing, unknown or wrong.
pub fn asked_list(
    list: Option<pb::RightsList>,
    fault: fn(&Entry) -> Option<&'static str>,
) -> Result<Vec<Entry>, Status> {
    let list = list.ok_or_else(|| Status::invalid_argument("a list is missing"))?;
    if list.version != LIST_VERSION {
        let why = "a list is of a version that this server does not know";
        return Err(Status::invalid_argument(why));
    }
    let entries = list.entries.into_iter().map(|entry| {
        let entry = asked_entry(entry)?;
        fault(&entry).map_or(Ok(entry), Err)
    });
    let entries: Result<Vec<_>, _> = entries.collect();
    entries.map_err(Status::invalid_argument)
}

fn told_entry(entry: Entry) -> pb::RightsEntry {
    use pb::rights_entry::Who as Told;
    let who = match entry.who {
        Who::Identity { issuer, subject } => Told::Identity(pb::NamedByIssuer {
            issuer,
            name: subject,
        }),
        Who::Group { issuer, name } => Told::Group(pb::NamedByIssuer { issuer, name }),
        Who::Every => Told::Every(true),
        Who::Anyone => Told::Anyone(true),
    };
    let effect = if entry.allow {
        pb::RightsEffect::Allow
    } else {
        pb::RightsEffect::Deny
    };
    let rights = RIGHTS.iter().filter(|(_, right)| entry.rights.has(*right));
    pb::RightsEntry {
        who: Some(who),
        effect: effect.into(),
        rights: rights.map(|(right, _)| (*right).into()).collect(),
        itself: entry.applies_to.itself,
        files: entry.applies_to.files,
        directories: entry.applies_to.directories,
    }
}

/// A list as an answer has it.
#[must_use]
pub fn told_list(list: Vec<Entry>) -> pb::RightsList {
    pb::RightsList {
        version: LIST_VERSION,
        entries: list.into_iter().map(told_entry).collect(),
    }
}

/// Which change a request says that it replaces. `None`: there was none.
///
/// # Errors
/// `INVALID_ARGUMENT`: it is no id.
pub fn asked_replaces(replaces: &str) -> Result<Option<Uuid>, Status> {
    if replaces.is_empty() {
        return Ok(None);
    }
    let change = Uuid::parse_str(replaces);
    change
        .map(Some)
        .map_err(|_| Status::invalid_argument("replaces is not the id of a change"))
}

/// What was set, and by which change; nothing, and an empty id.
fn told<T>(set: Option<Set<T>>) -> (Option<T>, String) {
    set.map_or((None, String::new()), |set| {
        (Some(set.what), set.change.to_string())
    })
}

impl ControlGrpc {
    /// Where rights are recorded, if this node can record them now.
    pub(super) async fn ready_rights(&self) -> Result<Arc<dyn RightsRegistry>, Status> {
        let registry = self.rights.as_ref().ok_or_else(|| {
            Status::failed_precondition("a server without a control-plane group keeps no rights")
        })?;
        registry.ready().await?;
        Ok(Arc::clone(registry))
    }

    pub(super) async fn namespace_rights(
        &self,
        request: Request<pb::GetNamespaceRightsRequest>,
    ) -> Result<Response<pb::GetNamespaceRightsResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let namespace = asked_namespace(request.get_ref().namespace_id.as_ref())?;
        let registry = self.ready_rights().await?;
        let (set, source) = registry.namespace(tenant, namespace).await?;
        let (list, change) = told(set);
        let source = match source {
            Source::Stored => pb::RightsSource::Set,
            Source::Development => pb::RightsSource::Development,
            Source::Nothing => pb::RightsSource::Nothing,
            // Such a server has no registry that could say so.
            Source::OneNode => pb::RightsSource::Unspecified,
        };
        let list = list.map(told_list);
        Ok(Response::new(pb::GetNamespaceRightsResponse {
            list,
            change,
            source: source.into(),
        }))
    }

    pub(super) async fn change_namespace_rights(
        &self,
        request: Request<pb::SetNamespaceRightsRequest>,
    ) -> Result<Response<pb::SetNamespaceRightsResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let actor = control_actor(&request);
        let req = request.into_inner();
        let namespace = asked_namespace(req.namespace_id.as_ref())?;
        let list = asked_list(req.list, entry_fault)?;
        let replaces = asked_replaces(&req.replaces)?;
        let recorder = Arc::clone(self.require_audit("SetNamespaceRights")?);
        let registry = self.ready_rights().await?;
        let action = ControlAuditAction::ChangeRights {
            tenant,
            namespace: Some(namespace),
        };
        let change = audited(recorder, actor, action, move || async move {
            let set = registry.set_namespace(tenant, namespace, list, replaces);
            set.await
        });
        let change = change.await?.to_string();
        Ok(Response::new(pb::SetNamespaceRightsResponse { change }))
    }

    pub(super) async fn namespace_policy(
        &self,
        request: Request<pb::GetNamespacePolicyRequest>,
    ) -> Result<Response<pb::GetNamespacePolicyResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let bucket = request.into_inner().bucket;
        let registry = self.ready_rights().await?;
        let set = registry.policy(tenant, NamespaceId::named(&bucket)).await?;
        let (policy, change) = told(set);
        let policy = policy.flatten().map(|p| policy_text::write(&p, &bucket));
        Ok(Response::new(pb::GetNamespacePolicyResponse {
            policy,
            change,
        }))
    }

    pub(super) async fn change_namespace_policy(
        &self,
        request: Request<pb::SetNamespacePolicyRequest>,
    ) -> Result<Response<pb::SetNamespacePolicyResponse>, Status> {
        use pb::set_namespace_policy_request::What;
        let tenant = require_tenant_admin(&request)?;
        let actor = control_actor(&request);
        let req = request.into_inner();
        let namespace = NamespaceId::named(&req.bucket);
        let policy = match req.what {
            Some(What::Policy(text)) => {
                let policy = policy_text::read(&text, &req.bucket);
                Some(policy.map_err(Status::invalid_argument)?)
            }
            Some(What::Remove(true)) => None,
            _ => return Err(Status::invalid_argument("a policy is missing")),
        };
        let note = policy.as_ref().map(policy_text::note).unwrap_or_default();
        let replaces = asked_replaces(&req.replaces)?;
        let recorder = Arc::clone(self.require_audit("SetNamespacePolicy")?);
        let registry = self.ready_rights().await?;
        let action = ControlAuditAction::ChangePolicy {
            tenant,
            namespace,
            remove: policy.is_none(),
            by: None,
        };
        let change = audited(recorder, actor, action, move || async move {
            let set = registry.set_policy(tenant, namespace, policy, replaces);
            set.await
        });
        let change = change.await?.to_string();
        Ok(Response::new(pb::SetNamespacePolicyResponse {
            change,
            note,
        }))
    }

    pub(super) async fn tenant_rights(
        &self,
        request: Request<pb::GetTenantRightsRequest>,
    ) -> Result<Response<pb::GetTenantRightsResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let set = self.ready_rights().await?.tenant(tenant).await?;
        let (settings, change) = told(set);
        let rights = settings.map(|settings| pb::TenantRights {
            who_makes_namespaces: Some(told_list(settings.who_makes_namespaces)),
            new_namespace: Some(told_list(settings.new_namespace)),
        });
        Ok(Response::new(pb::GetTenantRightsResponse {
            rights,
            change,
        }))
    }

    pub(super) async fn change_tenant_rights(
        &self,
        request: Request<pb::SetTenantRightsRequest>,
    ) -> Result<Response<pb::SetTenantRightsResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let actor = control_actor(&request);
        let req = request.into_inner();
        let rights = req.rights;
        let rights = rights.ok_or_else(|| Status::invalid_argument("rights are missing"))?;
        let settings = TenantRights {
            who_makes_namespaces: asked_list(rights.who_makes_namespaces, maker_fault)?,
            new_namespace: asked_list(rights.new_namespace, entry_fault)?,
        };
        let replaces = asked_replaces(&req.replaces)?;
        let recorder = Arc::clone(self.require_audit("SetTenantRights")?);
        let registry = self.ready_rights().await?;
        let action = ControlAuditAction::ChangeRights {
            tenant,
            namespace: None,
        };
        let change = audited(recorder, actor, action, move || async move {
            registry.set_tenant(tenant, settings, replaces).await
        });
        let change = change.await?.to_string();
        Ok(Response::new(pb::SetTenantRightsResponse { change }))
    }
}

#[cfg(test)]
pub(crate) mod tests;
