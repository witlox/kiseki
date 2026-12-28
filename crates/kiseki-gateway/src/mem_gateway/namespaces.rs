//! Namespaces as requesters ask for them: to make one, to see which there are, to
//! remove one, to narrow what may be done in one (ADR-059 D6, D8, D9). A tenant's admin and
//! an operator have other ways.

use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_common::rights::{
    granted, may_see_namespace, of_new_namespace, Entry, Identity, NamespaceRights, Place, Policy,
    Requester, Right, Source,
};
use kiseki_composition::rights::StoredList;
use kiseki_control::policy_text;

use super::rights::{
    AskedPolicy, MayMake, NamespaceNow, NoIdentity, RightsSource, RightsUnavailable,
};
use super::{new_namespace, register_new_namespace, same_tenant, InMemoryGateway};
use crate::error::GatewayError;

/// A namespace that a requester makes. Whoever makes it here has asked whether they
/// may.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewNamespace {
    /// What the name comes to.
    pub id: NamespaceId,
    /// The requester's.
    pub tenant: OrgId,
    /// What the requester calls it. It is the tenant's (`I-L7`).
    pub name: String,
    /// Its list, if it gets one of its own.
    pub list: Option<Vec<Entry>>,
}

/// Somebody has a namespace of that name already, in this tenant or in another.
#[must_use]
pub fn name_is_taken() -> GatewayError {
    GatewayError::PreconditionFailed("the namespace name is taken".into())
}

fn cannot_tell(_: RightsUnavailable) -> GatewayError {
    let why = "ADR-059: this node cannot tell now which rights count here";
    GatewayError::ServiceUnavailable(why.into())
}

impl InMemoryGateway {
    fn rights_kept(&self) -> Option<Arc<dyn RightsSource>> {
        let source = self.rights_source.read();
        source.lock_or_die("mem_gateway.rights_source").clone()
    }

    /// [`GatewayOps::identity`](crate::ops::GatewayOps::identity).
    pub(super) async fn who_shows(
        &self,
        tenant: OrgId,
        token: &str,
    ) -> Result<Identity, GatewayError> {
        let Some(source) = self.rights_kept() else {
            let why = "this server keeps no identity providers";
            return Err(GatewayError::AuthenticationFailed(why.into()));
        };
        source.identity(tenant, token).await.map_err(|e| match e {
            NoIdentity::Refused(why) => GatewayError::AuthenticationFailed(why),
            NoIdentity::Unavailable => {
                let why = "this node cannot tell now whom the token belongs to; retry";
                GatewayError::ServiceUnavailable(why.into())
            }
        })
    }

    /// The list that a namespace of `who` gets.
    ///
    /// # Errors
    /// `AccessDenied`. `RightsListFull`: nobody could make anything in it.
    async fn list_of_new_namespace(
        &self,
        who: &Requester,
    ) -> Result<Option<Vec<Entry>>, GatewayError> {
        if (who.tenant() == OrgId::CLUSTER) != who.is_cluster() {
            return Err(GatewayError::AccessDenied);
        }
        let Some(source) = self.rights_kept().filter(|_| !who.is_cluster()) else {
            return Ok(None);
        };
        let beside = match source.new_namespace(who).await.map_err(cannot_tell)? {
            MayMake::No => return Err(GatewayError::AccessDenied),
            MayMake::Unset => return Ok(None),
            MayMake::With(beside) => beside,
        };
        let list = of_new_namespace(who.maker(), beside);
        if StoredList::of(&list).is_err() || !StoredList::leaves_room(&list) {
            return Err(GatewayError::RightsListFull);
        }
        Ok(Some(list))
    }

    /// Make a namespace, with the list that it has from its first moment on.
    ///
    /// # Errors
    /// `AccessDenied`, whether there is one or not. `PreconditionFailed`: there is
    /// one, whoever has it, or somebody else was faster. And what the provisioner
    /// says. Then it is not registered here either: a namespace of this node's own
    /// would be unrecorded and off the map (ADR-033 §1, `I-A7`).
    pub(super) async fn make(
        &self,
        who: &Requester,
        id: NamespaceId,
        name: &str,
    ) -> Result<(), GatewayError> {
        let list = self.list_of_new_namespace(who).await?;
        if (id == NamespaceId::AUDIT_SEGMENTS) != who.is_cluster() {
            return Err(name_is_taken());
        }
        let there = |gateway: &Self| gateway.compositions.namespace(id).is_some();
        if there(self) || self.mapped_tenant(id).is_some() {
            return Err(name_is_taken());
        }
        let tenant = who.tenant();
        let name = name.to_owned();
        let new = NewNamespace {
            id,
            tenant,
            name,
            list,
        };
        let provisioner = self.namespace_provisioner.read();
        let provisioner = provisioner.lock_or_die("mem_gateway.provisioner").clone();
        if let Some(provisioner) = provisioner {
            provisioner.provision(&new).await?;
        }
        crate::recording::saw(id, None);
        // Where the control plane has them, sealed, this node keeps none (`I-L7`).
        let source = self.rights_kept();
        if source.is_none_or(|source| !source.keeps_names()) {
            let names = || self.names_here.lock().lock_or_die("mem_gateway.names_here");
            names().insert(id, (tenant, new.name));
        }
        if there(self) {
            return Ok(());
        }
        let registered = register_new_namespace(&self.compositions, tenant, id).await;
        if registered.is_err() && self.mapped_tenant(id).is_some() {
            // The control plane registers it on every node, so the delta was
            // a second copy of that news, and its loss costs nothing.
            self.compositions.add_namespace(new_namespace(tenant, id));
            return Ok(());
        }
        registered
    }

    /// Whether `who` may know of a namespace of its tenant.
    ///
    /// # Errors
    /// `ServiceUnavailable` if this node cannot tell.
    async fn may_see(&self, who: &Requester, id: NamespaceId) -> Result<bool, GatewayError> {
        let Some(source) = self.rights_kept() else {
            return Ok(true);
        };
        let now = source.namespace(who.tenant(), id, super::asked::OLDEST_RIGHTS);
        let now = now.await.map_err(cannot_tell)?;
        Ok(may_see_namespace(who, &now.rights.list))
    }

    /// As [`crate::ops::GatewayOps::see_namespace`]. The caller has met the floor and
    /// found the namespace to be the tenant's.
    pub(super) async fn seen(&self, who: &Requester, id: NamespaceId) -> Result<(), GatewayError> {
        if self.may_see(who, id).await? {
            return Ok(());
        }
        // That it exists is no secret inside its tenant (`I-Acc5`).
        Err(GatewayError::AccessDenied)
    }

    /// The names of the namespaces that `who` may know of, in their order. One that no
    /// requester made has none.
    ///
    /// # Errors
    /// `ServiceUnavailable` if this node cannot tell.
    pub(super) async fn names_of_namespaces(
        &self,
        who: &Requester,
    ) -> Result<Vec<String>, GatewayError> {
        let tenant = who.tenant();
        let mut seen = Vec::new();
        if let Some(source) = self.rights_kept().filter(|source| source.keeps_names()) {
            let names = source.names(tenant).await;
            if names.is_err() {
                // "Gone" and not "try again" if it is the tenant's key that is gone.
                self.tenant_name_key(tenant).await?;
            }
            for ns in names.map_err(cannot_tell)? {
                if may_see_namespace(who, &ns.rights.list) {
                    seen.push(ns.name);
                }
            }
        } else {
            // A tenant whose key was destroyed has no names any more (`I-L7`).
            self.tenant_name_key(tenant).await?;
            for (id, name) in self.names_made_here(tenant) {
                if self.may_see(who, id).await? {
                    seen.push(name);
                }
            }
        }
        seen.sort();
        Ok(seen)
    }

    fn names_made_here(&self, tenant: OrgId) -> Vec<(NamespaceId, String)> {
        let names = self.names_here.lock().lock_or_die("mem_gateway.names_here");
        let own = |(id, (owner, name)): (&NamespaceId, &(OrgId, String))| {
            same_tenant(*owner, tenant).then(|| (*id, name.clone()))
        };
        names.iter().filter_map(own).collect()
    }

    /// As [`crate::ops::GatewayOps::remove_namespace`], for a namespace that `who` may
    /// know of.
    pub(super) async fn remove(
        &self,
        who: &Requester,
        id: NamespaceId,
    ) -> Result<(), GatewayError> {
        if let Some(source) = self.rights_kept() {
            let now = source.namespace(who.tenant(), id, super::asked::OLDEST_RIGHTS);
            let now = now.await.map_err(cannot_tell)?;
            if !granted(who, Right::Delete, Place::Namespace, &now.rights, "") {
                return Err(GatewayError::AccessDenied);
            }
        }
        // Every shard would have to agree that it is empty and to take no write from
        // then on. "Done" for nothing done is worse than a no.
        let why = "a namespace cannot be removed yet";
        Err(GatewayError::OperationNotSupported(why.into()))
    }

    /// The rights of a namespace that `who` may change them of, by a copy confirmed no
    /// longer than `within` ago.
    ///
    /// # Errors
    /// `AccessDenied`. `OperationNotSupported`: this server keeps none.
    async fn rights_to_change(
        &self,
        who: &Requester,
        id: NamespaceId,
        within: Duration,
    ) -> Result<NamespaceNow, GatewayError> {
        let source = self.rights_kept().filter(|source| source.keeps_names());
        let source = source.ok_or_else(|| {
            let why = "a server without a control plane keeps no policy";
            GatewayError::OperationNotSupported(why.into())
        })?;
        let now = source.namespace(who.tenant(), id, within).await;
        if now.is_err() {
            // "Gone" and not "try again" if it is the tenant's key that is gone.
            self.tenant_name_key(who.tenant()).await?;
        }
        let now = now.map_err(cannot_tell)?;
        if granted(who, Right::ChangeRights, Place::Namespace, &now.rights, "") {
            return Ok(now);
        }
        Err(GatewayError::AccessDenied)
    }

    /// As [`crate::ops::GatewayOps::namespace_policy`], for a namespace of the tenant.
    pub(super) async fn policy_of(
        &self,
        who: &Requester,
        id: NamespaceId,
    ) -> Result<Option<Policy>, GatewayError> {
        // Whoever has just changed it, on whatever node, sees that.
        let now = self.rights_to_change(who, id, Duration::ZERO).await?;
        Ok(now.rights.policy)
    }

    /// As [`crate::ops::GatewayOps::change_namespace_policy`], for a namespace of the tenant.
    pub(super) async fn change_policy(
        &self,
        who: &Requester,
        id: NamespaceId,
        policy: AskedPolicy<'_>,
    ) -> Result<String, GatewayError> {
        // The leader judges it. What is certain to be refused does not get that far.
        // A "no" is only final by a copy of now: nobody tries again after one.
        let mut now = self
            .rights_to_change(who, id, super::asked::OLDEST_RIGHTS)
            .await;
        if !matches!(&now, Ok(now) if now.source == Source::Stored) {
            now = self.rights_to_change(who, id, Duration::ZERO).await;
        }
        let now = now?;
        if policy.text.is_some() && now.source != Source::Stored {
            let why = "nobody set rights for this bucket, and a policy only narrows them: the \
                       tenant's admin sets its list first";
            return Err(GatewayError::InvalidArgument(why.into()));
        }
        let read = |text| policy_text::read(text, policy.bucket);
        let read = policy.text.map(read).transpose();
        let read = read.map_err(GatewayError::InvalidArgument)?;
        let rights = NamespaceRights {
            list: now.rights.list,
            policy: read.clone(),
        };
        let still = granted(who, Right::ChangeRights, Place::Namespace, &rights, "");
        if !still && !policy.may_lock_out {
            let why = "this policy would not let you change it again: allow yourself \
                       kiseki:ChangeRights on the bucket itself, or say that you mean it with \
                       the header x-amz-confirm-remove-self-bucket-access: true";
            return Err(GatewayError::InvalidArgument(why.into()));
        }
        let changes = self.changes_policies.get().ok_or_else(|| {
            let why = "this node cannot change a policy yet; retry";
            GatewayError::ServiceUnavailable(why.into())
        })?;
        changes.change(who, id, policy).await?;
        Ok(read.as_ref().map(policy_text::note).unwrap_or_default())
    }
}
