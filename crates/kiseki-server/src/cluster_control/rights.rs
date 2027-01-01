//! ADR-059 D8: the rights inside a tenant that the control plane keeps, each
//! record sealed under the tenant's key (`I-Acc8`). [`KeptRights`] reads them for
//! the gateway, and [`RightsAdmin`] changes them for the tenant's admin.

use std::slice;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::rights::{
    granted, in_force, may_make_namespace, of_new_namespace, on_one_node, Entry, Identity,
    NamespaceRights, Place, Policy, Requester, Right, Source, Statement, TenantRights, Unset, Who,
};
use kiseki_composition::naming::{NameKey, NameKeySource};
use kiseki_composition::rights::{JudgedBy, ListError, RecordError, SealedRecord, StoredList};
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_control::idp::kerberos::{NewKey, Secret, Service, Services};
use kiseki_control::idp::providers::{Change, Providers};
use kiseki_control::rights::{RightsRegistry, Set};
use kiseki_gateway::mem_gateway::rights::{
    MayMake, NamedNamespace, NamespaceNow, NoIdentity, RightsSource, RightsUnavailable, SeenNow,
};
use kiseki_keymanager::kerberos::{Etype, Keytab};
use tonic::{Code, Status};
use uuid::Uuid;

use super::current::{Current, CATCH_UP_WAIT, MAX_AGE};
use super::hold_registry::ControlRaftRegistry;
use super::provider_keys::AsksForKeys;
use super::{ControlCommand, ControlStateMachine, OpenRaftControlStore};

/// The rights in this node's copy of the control plane.
pub(crate) struct KeptRights {
    pub(super) copy: Arc<Current>,
    pub(super) keys: Arc<dyn NameKeySource>,
    /// The bootstrap tenant, if the cluster is run for development without TLS.
    development: Option<OrgId>,
    pub(super) remembered: super::identities::Remembered,
    /// Where to ask for signing keys, if the cluster may fetch any.
    fetching: OnceLock<Arc<dyn AsksForKeys>>,
}

impl KeptRights {
    pub(crate) fn new(
        copy: Arc<Current>,
        keys: Arc<dyn NameKeySource>,
        development: Option<OrgId>,
    ) -> Self {
        Self {
            copy,
            keys,
            development,
            remembered: super::identities::Remembered::default(),
            fetching: OnceLock::new(),
        }
    }

    /// From now on, asks there for a signing key that the control plane does not have.
    pub(super) fn ask_for_keys(&self, whom: Arc<dyn AsksForKeys>) {
        // Set once, when the server starts.
        let _ = self.fetching.set(whom);
    }

    pub(super) fn fetching(&self) -> Option<&Arc<dyn AsksForKeys>> {
        self.fetching.get()
    }

    /// The list and policy that somebody set for a namespace of `tenant`.
    async fn set_for(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        sealed: Option<&SealedRecord>,
    ) -> Result<Option<Set<(NamespaceRights, JudgedBy)>>, RecordError> {
        let Some(sealed) = sealed else {
            return Ok(None);
        };
        let key = self.keys.name_key(tenant).await?;
        let what = sealed.open_namespace(namespace, key.as_ref())?;
        let change = sealed.set_by();
        Ok(Some(Set { what, change }))
    }

    async fn settings(
        &self,
        state: &ControlStateMachine,
        tenant: OrgId,
    ) -> Result<Option<Set<TenantRights>>, RecordError> {
        let Some(sealed) = state.tenant_rights(tenant).await else {
            return Ok(None);
        };
        let key = self.keys.name_key(tenant).await?;
        open_settings(&sealed, tenant, key.as_ref()).map(Some)
    }

    /// The identity providers of `tenant`, if it ever had one.
    async fn providers(
        &self,
        state: &ControlStateMachine,
        tenant: OrgId,
    ) -> Result<Option<Set<Providers>>, RecordError> {
        let Some(sealed) = state.tenant_providers(tenant).await else {
            return Ok(None);
        };
        let key = self.keys.name_key(tenant).await?;
        let what = sealed.open_providers(tenant, key.as_ref())?;
        let change = sealed.set_by();
        Ok(Some(Set { what, change }))
    }

    /// What people of `tenant` get Kerberos tickets for, with the keys.
    pub(super) async fn services(
        &self,
        state: &ControlStateMachine,
        tenant: OrgId,
    ) -> Result<Services, RecordError> {
        let sealed = state.tenant_services(tenant).await;
        if sealed.is_empty() {
            return Ok(Services::new());
        }
        let key = self.keys.name_key(tenant).await?;
        let open = |(id, sealed): (Uuid, SealedRecord)| {
            Ok((id, sealed.open_service::<Service>(tenant, key.as_ref())?))
        };
        sealed.into_iter().map(open).collect()
    }

    async fn unset(&self, state: &ControlStateMachine, tenant: OrgId) -> Unset {
        Unset {
            development: self.development == Some(tenant),
            has_settings: state.tenant_rights(tenant).await.is_some(),
        }
    }
}

impl KeptRights {
    /// What `namespace` gets from the start, with `change`, that an operator makes for `tenant`: what
    /// the tenant's settings give a new one. It has no maker in the tenant. `None`:
    /// there are no settings. `key` is the tenant's: who holds what other tenants wait for
    /// has it before. Without it, it is asked for if there are settings.
    ///
    /// # Errors
    /// [`RightsUnavailable`]: it must not be made then, without what they give.
    pub(crate) async fn list_of_an_operators(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        change: Uuid,
        key: Option<&dyn NameKey>,
    ) -> Result<Option<SealedRecord>, RightsUnavailable> {
        let now = self.copy.confirm_now().await;
        now.map_err(|_| RightsUnavailable)?;
        let state = self.copy.recent(MAX_AGE).await;
        let state = state.map_err(|_| RightsUnavailable)?;
        let unread = |e| unavailable(tenant, Some(namespace), e);
        let Some(sealed) = state.tenant_rights(tenant).await else {
            return Ok(None);
        };
        let asked;
        let key = if let Some(key) = key {
            key
        } else {
            let key = self.keys.name_key(tenant).await;
            asked = key.map_err(|e| unread(e.into()))?;
            asked.as_ref()
        };
        let settings = open_settings(&sealed, tenant, key).map_err(unread)?;
        let rights = NamespaceRights {
            list: of_new_namespace(None, settings.what.new_namespace),
            policy: None,
        };
        let judged_by = JudgedBy::default();
        SealedRecord::of_namespace(namespace, &rights, &judged_by, change, key)
            .map(Some)
            .map_err(unread)
    }
}

fn open_settings(
    sealed: &SealedRecord,
    tenant: OrgId,
    key: &dyn NameKey,
) -> Result<Set<TenantRights>, RecordError> {
    let what = sealed.open_tenant(tenant, key)?;
    let change = sealed.set_by();
    Ok(Set { what, change })
}

pub(super) fn unavailable(
    tenant: OrgId,
    namespace: Option<NamespaceId>,
    e: RecordError,
) -> RightsUnavailable {
    let (tenant, namespace) = (tenant.0, namespace.map(|ns| ns.0));
    tracing::warn!(%tenant, ?namespace, error = %e, "rights that the control plane has cannot be read");
    RightsUnavailable
}

#[tonic::async_trait]
impl RightsSource for KeptRights {
    async fn namespace(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        within: Duration,
    ) -> Result<NamespaceNow, RightsUnavailable> {
        let state = self
            .copy
            .recent(within)
            .await
            .map_err(|_| RightsUnavailable)?;
        let (mut owner, mut sealed) = state.namespace_rights(namespace).await;
        if owner.is_none() {
            // It may be so new that this node has not heard of it, nor of its list.
            let now = self.copy.confirm_now().await;
            now.map_err(|_| RightsUnavailable)?;
            (owner, sealed) = state.namespace_rights(namespace).await;
        }
        if owner != Some(tenant) {
            return Err(RightsUnavailable);
        }
        let set = self.set_for(tenant, namespace, sealed.as_ref()).await;
        let set = set.map_err(|e| unavailable(tenant, Some(namespace), e))?;
        let (rights, judged_by) = set.map(|set| set.what).unzip();
        let (rights, source) = in_force(rights, self.unset(&state, tenant).await);
        Ok(NamespaceNow {
            rights,
            source,
            judged_by: judged_by.unwrap_or_default(),
        })
    }

    async fn new_namespace(&self, requester: &Requester) -> Result<MayMake, RightsUnavailable> {
        let tenant = requester.tenant();
        // The namespace keeps what it gets now, so this is not decided by an old copy.
        let now = self.copy.confirm_now().await;
        now.map_err(|_| RightsUnavailable)?;
        let state = self.copy.recent(MAX_AGE).await;
        let state = state.map_err(|_| RightsUnavailable)?;
        let settings = self.settings(&state, tenant).await;
        let settings = settings.map_err(|e| unavailable(tenant, None, e))?;
        let settings = settings.map(|set| set.what);
        let unset = self.unset(&state, tenant).await;
        if !may_make_namespace(requester, settings.as_ref(), unset.development) {
            return Ok(MayMake::No);
        }
        Ok(match settings {
            Some(settings) => MayMake::With(settings.new_namespace),
            None if unset.development => MayMake::Unset,
            None => MayMake::With(Vec::new()),
        })
    }

    async fn identity(&self, tenant: OrgId, token: &str) -> Result<Identity, NoIdentity> {
        // Before 1970 nothing holds.
        let now = || {
            let now = SystemTime::now().duration_since(UNIX_EPOCH);
            now.map_or(u64::MAX, |now| now.as_secs())
        };
        self.who_shows(tenant, token, now).await
    }

    async fn names_nobody(&self, tenant: OrgId, who: &Who) -> Result<bool, RightsUnavailable> {
        let providers = self.providers_now(tenant).await;
        let providers = providers.map_err(|_| RightsUnavailable)?;
        Ok(providers.is_some_and(|providers| providers.names_nobody(who)))
    }

    fn keeps_names(&self) -> bool {
        true
    }

    async fn names(&self, tenant: OrgId) -> Result<Vec<NamedNamespace>, RightsUnavailable> {
        // Whoever makes a bucket on one node and lists on another finds it.
        let now = self.copy.confirm_now().await;
        now.map_err(|_| RightsUnavailable)?;
        let state = self.copy.recent(MAX_AGE).await;
        let state = state.map_err(|_| RightsUnavailable)?;
        let sealed = state.namespace_names(tenant).await;
        if sealed.is_empty() {
            return Ok(Vec::new());
        }
        let key = self.keys.name_key(tenant).await;
        let key = key.map_err(|e| unavailable(tenant, None, e.into()))?;
        let unset = self.unset(&state, tenant).await;
        let mut namespaces = Vec::with_capacity(sealed.len());
        for (id, name, rights) in sealed {
            let opened = name.open_name(id, key.as_ref()).and_then(|name| {
                let set = rights.map(|r| r.open_namespace(id, key.as_ref()));
                let set = set.transpose()?.map(|(rights, _)| rights);
                let (rights, _) = in_force(set, unset);
                Ok(NamedNamespace { name, rights })
            });
            match opened {
                Ok(namespace) => namespaces.push(namespace),
                Err(e) => drop(unavailable(tenant, Some(id), e)),
            }
        }
        Ok(namespaces)
    }
}

/// The rights on a server without a control plane, which is one of a single node.
/// Nothing can keep a provider, settings or lists there, so everybody of a tenant may do
/// everything but change rights (D8). An object that has a list of its own, from another
/// life of the store, is judged by it.
pub(crate) struct NothingKept;

#[tonic::async_trait]
impl RightsSource for NothingKept {
    async fn namespace(
        &self,
        _: OrgId,
        _: NamespaceId,
        _: Duration,
    ) -> Result<NamespaceNow, RightsUnavailable> {
        let (rights, source) = on_one_node();
        Ok(NamespaceNow {
            rights,
            source,
            judged_by: JudgedBy::default(),
        })
    }

    /// Making one is not changing rights, so everybody of the tenant may (D8).
    async fn new_namespace(&self, _: &Requester) -> Result<MayMake, RightsUnavailable> {
        Ok(MayMake::Unset)
    }
}

/// [`RightsRegistry`] over this node's control-plane Raft.
pub(crate) struct RightsAdmin {
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) store: Arc<OpenRaftControlStore>,
    pub(crate) kept: Arc<KeptRights>,
    pub(crate) seen: Arc<dyn SeenNow>,
}

pub(super) fn told(e: RecordError) -> Status {
    match e {
        RecordError::Key(DeltaCodecError::TenantShredded) => {
            Status::failed_precondition("the tenant's keys were destroyed")
        }
        RecordError::Key(e) => {
            Status::unavailable(format!("the tenant's keys are not to be had: {e}"))
        }
        RecordError::List(e) => Status::failed_precondition(e.to_string()),
    }
}

/// A list in the control plane is as long as one in a directory at the most.
fn sized(list: &[Entry]) -> Result<(), Status> {
    let stored = StoredList::of(list);
    let stored = stored.map_err(|e| Status::invalid_argument(e.to_string()));
    stored.map(drop)
}

/// As [`sized`], and what is made under `list` still has room for its maker's entry.
/// Without this, nobody could make anything there.
fn leaves_room(list: &[Entry]) -> Result<(), Status> {
    sized(list)?;
    room(StoredList::leaves_room(list))
}

const NAMES_NOBODY: &str = "an entry names somebody as their identity provider never does: \
     with the Kerberos realm that it has, names are in lower case, and have the realm if \
     `identity-provider list` says so";

/// Whom those of `new` name that are not in `old` just so. An entry that stays may name
/// somebody as they were once called. Another one with that name is a mistake: who denies
/// `Alice` something means `alice`.
fn in_new<'a, T: PartialEq>(
    new: &'a [T],
    old: &'a [T],
    whom: impl Fn(&'a T) -> &'a [Who],
) -> Vec<&'a Who> {
    let new = new.iter().filter(|new| !old.contains(new));
    new.flat_map(whom).collect()
}

fn in_new_entries<'a>(new: &'a [Entry], old: &'a [Entry]) -> Vec<&'a Who> {
    in_new(new, old, |entry| slice::from_ref(&entry.who))
}

fn room(there_is: bool) -> Result<(), Status> {
    there_is.then_some(()).ok_or_else(|| {
        let why = "the list leaves no room for the entry of whoever makes a file or directory: \
                   it needs fewer or shorter entries for files and directories";
        Status::invalid_argument(why)
    })
}

impl RightsAdmin {
    /// Makes `what` of `set`, the providers of `tenant` now.
    async fn change_these(
        &self,
        tenant: OrgId,
        (set, before): (Option<Set<Providers>>, Services),
        what: Change,
        seen: Option<Uuid>,
    ) -> Result<Uuid, Status> {
        let replaces = set.as_ref().map(|set| set.change);
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = now.map_err(|_| Status::internal("the clock is before 1970"))?;
        let services = before.clone();
        let now = now.as_secs();
        let made = kiseki_control::grpc::providers::make(set, services, what, seen, now);
        let (providers, services) = made?;
        let key = self.kept.keys.name_key(tenant).await;
        let key = key.map_err(|e| told(e.into()))?;
        let change = Uuid::new_v4();
        let sealed = SealedRecord::of_providers(tenant, &providers, change, key.as_ref());
        let providers = sealed.map_err(|e| match e {
            RecordError::List(ListError::TooLarge) => Status::failed_precondition(
                "the tenant's providers and their keys take too much room",
            ),
            e => told(e),
        })?;
        let gone = before.keys().filter(|id| !services.contains_key(id));
        let mut changed: Vec<_> = gone.map(|id| (*id, None)).collect();
        for (id, service) in &services {
            if before.get(id) != Some(service) {
                let sealed = SealedRecord::of_service(tenant, service, change, key.as_ref());
                changed.push((*id, Some(sealed.map_err(told)?)));
            }
        }
        let tenant_id = tenant;
        let (op, cmd) = if changed.is_empty() {
            let cmd = ControlCommand::SetTenantProviders {
                tenant_id,
                replaces,
                providers,
            };
            ("SetTenantProviders", cmd)
        } else {
            let cmd = ControlCommand::SetTenantServices {
                tenant_id,
                replaces,
                providers,
                services: changed,
            };
            ("SetTenantServices", cmd)
        };
        self.registry.at_leader(op, cmd).await?;
        Ok(change)
    }

    /// The providers of `tenant` and, if `what` is about them, its services, both as one
    /// change left them.
    async fn both(
        &self,
        state: &ControlStateMachine,
        tenant: OrgId,
        what: &Change,
    ) -> Result<(Option<Set<Providers>>, Services), Status> {
        // A change between the two readings is found by its `replaces`: it is of the first.
        let set = self.kept.providers(state, tenant).await.map_err(told)?;
        // One that cannot be read must not keep anybody from ending something.
        if let Change::End { .. } | Change::TakeAway { .. } | Change::Fetched { .. } = what {
            return Ok((set, Services::new()));
        }
        let services = self.kept.services(state, tenant).await.map_err(told)?;
        Ok((set, services))
    }

    /// All that was committed until now.
    async fn now(&self) -> Result<ControlStateMachine, Status> {
        let current = self.store.catch_up(CATCH_UP_WAIT).await;
        current.map_err(|e| Status::unavailable(e.to_string()))?;
        Ok(self.store.state())
    }

    /// The providers of `tenant`. `None`: it never had one, or its keys were destroyed.
    pub(super) async fn providers_of_the_living(
        &self,
        tenant: OrgId,
    ) -> Result<Option<Set<Providers>>, Status> {
        let state = self.now().await?;
        match self.kept.providers(&state, tenant).await {
            Err(RecordError::Key(DeltaCodecError::TenantShredded)) => Ok(None),
            set => set.map_err(told),
        }
    }

    /// Makes `rights` the namespace's instead of what the change `replaces` set.
    async fn put(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        rights: NamespaceRights,
        replaces: Option<Uuid>,
    ) -> Result<Uuid, Status> {
        let seen = self.seen.seen_now(tenant, namespace).await.map_err(|e| {
            Status::unavailable(format!("not sure what is in the namespace now: {e}"))
        })?;
        let key = self.kept.keys.name_key(tenant).await;
        let key = key.map_err(|e| told(e.into()))?;
        let change = Uuid::new_v4();
        let sealed = SealedRecord::of_namespace(namespace, &rights, &seen, change, key.as_ref());
        let cmd = ControlCommand::SetNamespaceRights {
            tenant_id: tenant,
            namespace_id: namespace,
            replaces,
            rights: sealed.map_err(|e| match e {
                RecordError::List(ListError::TooLarge) => Status::invalid_argument(
                    "the bucket's list and its policy take too much room together",
                ),
                e => told(e),
            })?,
        };
        self.registry.at_leader("SetNamespaceRights", cmd).await?;
        Ok(change)
    }

    /// Refuses `new` if one of them is somebody by a text that their provider never uses
    /// (ADR-059 D3, step 9).
    async fn names_somebody(
        &self,
        state: &ControlStateMachine,
        tenant: OrgId,
        new: Vec<&Who>,
    ) -> Result<(), Status> {
        if new.is_empty() {
            return Ok(());
        }
        let set = self.kept.providers(state, tenant).await.map_err(told)?;
        let Some(set) = set else {
            return Ok(());
        };
        if new.into_iter().any(|who| set.what.names_nobody(who)) {
            return Err(Status::invalid_argument(NAMES_NOBODY));
        }
        Ok(())
    }

    async fn set_now(
        &self,
        state: &ControlStateMachine,
        tenant: OrgId,
        namespace: NamespaceId,
    ) -> Result<Option<Set<NamespaceRights>>, Status> {
        let (owner, sealed) = state.namespace_rights(namespace).await;
        if owner != Some(tenant) {
            return Err(Status::not_found("the tenant has no such namespace"));
        }
        let set = self.kept.set_for(tenant, namespace, sealed.as_ref());
        let set = set.await.map_err(told)?;
        Ok(set.map(
            |Set {
                 what: (what, _),
                 change,
             }| Set { what, change },
        ))
    }
}

/// How often a change is judged again because somebody else changed the rights meanwhile.
const TRIES: usize = 3;

/// For somebody who is not the tenant's admin ([`super::policies`]).
impl RightsAdmin {
    pub(super) async fn name_key(&self, tenant: OrgId) -> Result<Arc<dyn NameKey>, Status> {
        let key = self.kept.keys.name_key(tenant).await;
        key.map_err(|e| told(e.into()))
    }

    /// The policy of `namespace`, if the rights that are in force now let `who` change it.
    ///
    /// # Errors
    /// `PERMISSION_DENIED`: they do not.
    pub(super) async fn policy_for(
        &self,
        who: &Requester,
        namespace: NamespaceId,
    ) -> Result<Option<Policy>, Status> {
        let (.., set) = self.for_whom(who, namespace).await?;
        Ok(set.and_then(|set| set.what.policy))
    }

    /// Give `namespace` this policy, or none, in place of `there`, if the rights that are
    /// in force then let `who` do so.
    ///
    /// # Errors
    /// `PERMISSION_DENIED`: they do not. `FAILED_PRECONDITION`: somebody else set another
    /// policy meanwhile.
    pub(super) async fn set_policy_for(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        there: Option<Policy>,
        policy: Option<Policy>,
    ) -> Result<(), Status> {
        let mut tries = 1;
        loop {
            let (state, tenant, set) = self.for_whom(who, namespace).await?;
            if set.as_ref().and_then(|set| set.what.policy.as_ref()) != there.as_ref() {
                return Err(Status::failed_precondition(
                    "somebody else changed the policy meanwhile",
                ));
            }
            let of = (tenant, namespace);
            let done = self.put_policy(&state, of, set, policy.clone(), None);
            match done.await {
                Err(e) if e.code() == Code::FailedPrecondition && tries < TRIES => tries += 1,
                done => return done.map(drop),
            }
        }
    }

    async fn for_whom(
        &self,
        who: &Requester,
        namespace: NamespaceId,
    ) -> Result<(ControlStateMachine, OrgId, Option<Set<NamespaceRights>>), Status> {
        let tenant = who.tenant();
        let state = self.now().await?;
        let set = self.set_now(&state, tenant, namespace).await?;
        let unset = self.kept.unset(&state, tenant).await;
        let (rights, _) = in_force(set.as_ref().map(|set| set.what.clone()), unset);
        if granted(who, Right::ChangeRights, Place::Namespace, &rights, "") {
            return Ok((state, tenant, set));
        }
        Err(Status::permission_denied("their rights do not allow it"))
    }

    /// Put `policy` in place of the one in `set`, which was read just now.
    async fn put_policy(
        &self,
        state: &ControlStateMachine,
        (tenant, namespace): (OrgId, NamespaceId),
        set: Option<Set<NamespaceRights>>,
        policy: Option<Policy>,
        replaces: Option<Uuid>,
    ) -> Result<Uuid, Status> {
        fn statements(policy: Option<&Policy>) -> &[Statement] {
            policy.map_or(&[], |policy| &policy.statements)
        }
        // With a policy stored for it, it would have an empty list, that nobody set.
        let set = set.ok_or_else(|| {
            Status::failed_precondition(if policy.is_some() {
                "nobody set rights for this bucket, and a policy only narrows them: \
                 set its list first"
            } else {
                "the bucket has no policy"
            })
        })?;
        if replaces.is_some_and(|seen| seen != set.change) {
            return Err(Status::failed_precondition(
                "somebody else changed the rights of this bucket",
            ));
        }
        let old = statements(set.what.policy.as_ref());
        let new = in_new(statements(policy.as_ref()), old, |new| &new.who);
        self.names_somebody(state, tenant, new).await?;
        let list = set.what.list;
        let rights = NamespaceRights { list, policy };
        self.put(tenant, namespace, rights, Some(set.change)).await
    }
}

#[tonic::async_trait]
impl RightsRegistry for RightsAdmin {
    async fn ready(&self) -> Result<(), Status> {
        self.registry.leads().await
    }

    async fn namespace(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
    ) -> Result<(Option<Set<Vec<Entry>>>, Source), Status> {
        let state = self.now().await?;
        let set = self.set_now(&state, tenant, namespace).await?;
        let change = set.as_ref().map(|set| set.change);
        let unset = self.kept.unset(&state, tenant).await;
        let (rights, source) = in_force(set.map(|set| set.what), unset);
        let what = rights.list;
        Ok((change.map(|change| Set { what, change }), source))
    }

    async fn set_namespace(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        list: Vec<Entry>,
        replaces: Option<Uuid>,
    ) -> Result<Uuid, Status> {
        leaves_room(&list)?;
        let state = self.now().await?;
        // The policy stays as it is. If it is another one by the time that this is
        // committed, `replaces` no longer fits.
        let set = self.set_now(&state, tenant, namespace).await?;
        let old = set.as_ref().map_or(&[][..], |set| &set.what.list);
        let new = in_new_entries(&list, old);
        self.names_somebody(&state, tenant, new).await?;
        let policy = set.and_then(|set| set.what.policy);
        let rights = NamespaceRights { list, policy };
        self.put(tenant, namespace, rights, replaces).await
    }

    async fn policy(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
    ) -> Result<Option<Set<Option<Policy>>>, Status> {
        let state = self.now().await?;
        let set = self.set_now(&state, tenant, namespace).await?;
        Ok(set.map(|Set { what, change }| Set {
            what: what.policy,
            change,
        }))
    }

    async fn set_policy(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        policy: Option<Policy>,
        replaces: Option<Uuid>,
    ) -> Result<Uuid, Status> {
        let state = self.now().await?;
        let set = self.set_now(&state, tenant, namespace).await?;
        self.put_policy(&state, (tenant, namespace), set, policy, replaces)
            .await
    }

    async fn tenant(&self, tenant: OrgId) -> Result<Option<Set<TenantRights>>, Status> {
        let state = self.now().await?;
        self.kept.settings(&state, tenant).await.map_err(told)
    }

    async fn set_tenant(
        &self,
        tenant: OrgId,
        settings: TenantRights,
        replaces: Option<Uuid>,
    ) -> Result<Uuid, Status> {
        sized(&settings.who_makes_namespaces)?;
        let of_new = &settings.new_namespace;
        room(StoredList::leaves_room_in_new(of_new))?;
        let state = self.now().await?;
        let old = self.kept.settings(&state, tenant).await.map_err(told)?;
        let old = old.map(|set| set.what).unwrap_or_default();
        let mut new = in_new_entries(&settings.who_makes_namespaces, &old.who_makes_namespaces);
        new.extend(in_new_entries(&settings.new_namespace, &old.new_namespace));
        self.names_somebody(&state, tenant, new).await?;
        let key = self.kept.keys.name_key(tenant).await;
        let key = key.map_err(|e| told(e.into()))?;
        let change = Uuid::new_v4();
        let sealed = SealedRecord::of_tenant(tenant, &settings, change, key.as_ref());
        let cmd = ControlCommand::SetTenantRights {
            tenant_id: tenant,
            replaces,
            rights: sealed.map_err(told)?,
        };
        self.registry.at_leader("SetTenantRights", cmd).await?;
        Ok(change)
    }

    async fn providers(&self, tenant: OrgId) -> Result<Option<Set<Providers>>, Status> {
        let state = self.now().await?;
        self.kept.providers(&state, tenant).await.map_err(told)
    }

    async fn services(&self, tenant: OrgId) -> Result<Services, Status> {
        let state = self.now().await?;
        self.kept.services(&state, tenant).await.map_err(told)
    }

    fn read_keytab(&self, file: &[u8]) -> Result<(Vec<NewKey>, Vec<String>), Status> {
        let bad = |e: &str| Status::invalid_argument(e.to_owned());
        let read = Keytab::read(file).map_err(|e| bad(&e.to_string()))?;
        let mut left_out: Vec<_> = read.left_out.iter().map(ToString::to_string).collect();
        left_out.sort_unstable();
        left_out.dedup();
        if read.keys.is_empty() {
            return Err(bad(&format!(
                "no key in the keytab can be used; it has: {}",
                left_out.join(", ")
            )));
        }
        let new = read.keys.into_iter().map(|key| NewKey {
            service: key.service.unqualified(),
            realm: key.service.realm,
            version: key.version,
            kind: key.key.etype().number().into(),
            secret: Secret::from(key.key.bytes()),
        });
        Ok((new.collect(), left_out))
    }

    fn kind(&self, number: u16) -> String {
        Etype::of(number.into()).map_or_else(|| number.to_string(), |kind| kind.to_string())
    }

    async fn change_providers(
        &self,
        tenant: OrgId,
        what: Change,
        seen: Option<Uuid>,
    ) -> Result<Uuid, Status> {
        let mut tries = 3;
        loop {
            tries -= 1;
            let state = self.now().await?;
            let (set, services) = self.both(&state, tenant, &what).await?;
            let replaces = set.as_ref().map(|set| set.change);
            let now = (set, services);
            let done = self.change_these(tenant, now, what.clone(), seen).await;
            let refused = matches!(&done, Err(e) if e.code() == Code::FailedPrecondition);
            if !refused || seen.is_some() || tries == 0 {
                return done;
            }
            // Whoever does not say what they saw changes what there is. The cluster may have
            // put fetched keys there meanwhile, and a key is to go all the same.
            let state = self.now().await?;
            let sealed = state.tenant_providers(tenant).await;
            if sealed.map(|sealed| sealed.set_by()) == replaces {
                return done;
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
