//! The rights that a tenant's admin sets in the control plane (ADR-059 D8): a
//! namespace's list, and the tenant's own settings. The server implements this
//! over the control-plane Raft and the tenant's key.

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::rights::{Entry, Policy, Source, TenantRights};
use tonic::Status;
use uuid::Uuid;

use crate::idp::kerberos::{NewKey, Services};
use crate::idp::providers::{Change, Providers};

/// What somebody set, and the change that did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Set<T> {
    /// What they set.
    pub what: T,
    /// Whoever changes it names this one, so that nobody undoes a change that
    /// they have not seen.
    pub change: Uuid,
}

/// Where rights are recorded.
#[tonic::async_trait]
pub trait RightsRegistry: Send + Sync {
    /// Whether this node can record rights now. Asked before anything is written
    /// to the audit log.
    ///
    /// # Errors
    /// [`crate::access_keys::NOT_LEADER`]; `UNAVAILABLE` if nobody leads.
    async fn ready(&self) -> Result<(), Status>;

    /// The list of a namespace of `tenant`, if somebody set one, and where the
    /// rights that count for it now are from.
    ///
    /// # Errors
    /// The tenant has no such namespace; this node cannot tell whether its copy
    /// is current, or cannot open it.
    async fn namespace(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
    ) -> Result<(Option<Set<Vec<Entry>>>, Source), Status>;

    /// Give a namespace of `tenant` this list instead of the one that the change
    /// `replaces` set (`None`: it has none), and answer with this change.
    ///
    /// # Errors
    /// As [`Self::namespace`]; it has another list by now; not confirmed.
    async fn set_namespace(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        list: Vec<Entry>,
        replaces: Option<Uuid>,
    ) -> Result<Uuid, Status>;

    /// The policy of a namespace of `tenant`, and the change that set its list and its
    /// policy. `None`: nobody set either.
    ///
    /// # Errors
    /// As [`Self::namespace`].
    async fn policy(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
    ) -> Result<Option<Set<Option<Policy>>>, Status>;

    /// Give a namespace of `tenant` this policy, or none, and leave its list. `replaces`
    /// is the change that whoever sets it saw last, if they say so.
    ///
    /// # Errors
    /// As [`Self::set_namespace`]; it has no list, or not enough room.
    async fn set_policy(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        policy: Option<Policy>,
        replaces: Option<Uuid>,
    ) -> Result<Uuid, Status>;

    /// The settings of `tenant`, if somebody made any.
    ///
    /// # Errors
    /// As [`Self::namespace`].
    async fn tenant(&self, tenant: OrgId) -> Result<Option<Set<TenantRights>>, Status>;

    /// As [`Self::set_namespace`], for the settings of `tenant`.
    ///
    /// # Errors
    /// As [`Self::set_namespace`].
    async fn set_tenant(
        &self,
        tenant: OrgId,
        settings: TenantRights,
        replaces: Option<Uuid>,
    ) -> Result<Uuid, Status>;

    /// The identity providers of `tenant`, if somebody ever entered one.
    ///
    /// # Errors
    /// As [`Self::namespace`].
    async fn providers(&self, tenant: OrgId) -> Result<Option<Set<Providers>>, Status>;

    /// Make `change` to the identity providers of `tenant`, and answer with the id of
    /// this change. `seen` is the one that whoever makes it saw last, if they say so.
    ///
    /// # Errors
    /// It cannot be made ([`crate::grpc::providers::make`]); somebody else changed them at
    /// the same time; as [`Self::set_namespace`].
    async fn change_providers(
        &self,
        tenant: OrgId,
        change: Change,
        seen: Option<Uuid>,
    ) -> Result<Uuid, Status>;

    /// What a tenant gets tickets for, and the keys.
    ///
    /// # Errors
    /// As [`Self::providers`].
    async fn services(&self, tenant: OrgId) -> Result<Services, Status>;

    /// Reads a keytab. Why some of its keys are not used comes with it.
    ///
    /// # Errors
    /// It is none, or none of its keys can be used.
    fn read_keytab(&self, file: &[u8]) -> Result<(Vec<NewKey>, Vec<String>), Status>;

    /// What a kind of encryption is called.
    fn kind(&self, number: u16) -> String;
}
