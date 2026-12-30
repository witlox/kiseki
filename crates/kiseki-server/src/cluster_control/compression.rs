//! Whether what a tenant writes is compressed (`I-K14`, ADR-044).

use std::sync::Arc;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_control::compression::Compression;
use tonic::Status;

use super::commands::ControlCommand;
use super::current::{Current, CATCH_UP_WAIT};
use super::hold_registry::ControlRaftRegistry;
use super::store::OpenRaftControlStore;

/// Why a tenant to which HIPAA applies cannot turn it on.
pub(super) const NOT_WITH_HIPAA: &str =
    "HIPAA applies to the tenant: how well its data compresses must not be seen";

/// Whether what `tenant` writes to `namespace` is compressed, by this node's copy of the control
/// plane. Not if that copy may be older than a minute: the tenant's admin may have turned it off
/// since (ADR-044 C6).
pub(crate) async fn compresses(copy: &Current, namespace: NamespaceId, tenant: OrgId) -> bool {
    copy.is_recent() && copy.store().state().compresses(namespace, tenant).await
}

/// [`Compression`] over this node's control-plane Raft.
pub(crate) struct CompressionAdmin {
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) store: Arc<OpenRaftControlStore>,
}

#[tonic::async_trait]
impl Compression for CompressionAdmin {
    async fn ready(&self) -> Result<(), Status> {
        self.registry.leads().await
    }

    async fn of(&self, tenant: OrgId) -> Result<(bool, bool), Status> {
        let current = self.store.catch_up(CATCH_UP_WAIT).await;
        current.map_err(|e| Status::unavailable(e.to_string()))?;
        Ok(self.store.state().compression_of(tenant).await)
    }

    async fn turn(&self, tenant: OrgId, on: bool) -> Result<(), Status> {
        let tenant_id = tenant;
        let cmd = ControlCommand::SetCompression { tenant_id, on };
        self.registry.at_leader("SetCompression", cmd).await
    }
}

#[cfg(test)]
mod tests {
    use kiseki_composition::namespace::ComplianceTag::{self, Gdpr, Hipaa};
    use openraft::storage::RaftStateMachine as _;
    use openraft::RaftSnapshotBuilder as _;
    use tonic::Code;
    use uuid::Uuid;

    use super::super::access_keys::tests::{access_keys_from, OTHER, TENANT};
    use super::super::commands::NamespaceFidelity;
    use super::super::state_machine::{bootstrap_namespace, ControlStateMachine};
    use super::*;

    async fn admin() -> CompressionAdmin {
        let made = access_keys_from(Arc::default()).await;
        CompressionAdmin {
            registry: made.registry,
            store: made.store,
        }
    }

    async fn create(
        admin: &CompressionAdmin,
        tenant: OrgId,
        tags: &[ComplianceTag],
    ) -> NamespaceId {
        let ns = NamespaceId(Uuid::new_v4());
        let cmd = ControlCommand::CreateNamespace {
            namespace_id: ns.0.to_string(),
            tenant_id: tenant,
            shards: Vec::new(),
            fidelity: NamespaceFidelity {
                compliance_tags: tags.to_vec(),
                ..NamespaceFidelity::default()
            },
        };
        admin.registry.create_namespace(cmd).await.expect("created");
        ns
    }

    async fn tag(admin: &CompressionAdmin, tenant_id: OrgId, tag: ComplianceTag) {
        let tags = vec![tag];
        let cmd = ControlCommand::RecordTenantTags { tenant_id, tags };
        let set = admin.registry.at_leader("RecordTenantTags", cmd).await;
        set.expect("tagged");
    }

    /// `I-K14`: off until the tenant's admin turns it on, and then for that tenant's data only; not
    /// in a namespace with the HIPAA tag, nor in one that nobody knows here.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_is_on_where_the_tenant_wants_it_and_hipaa_does_not_apply() {
        let admin = admin().await;
        let plain = create(&admin, TENANT, &[Gdpr]).await;
        let hipaa = create(&admin, TENANT, &[Gdpr, Hipaa]).await;
        let theirs = create(&admin, OTHER, &[]).await;
        let unknown = NamespaceId(Uuid::from_u128(77));
        let state = admin.store.state();
        assert!(!state.compresses(plain, TENANT).await, "by default");
        // Until then a node of the version before can read the snapshots.
        let taken = state.clone().build_snapshot().await.unwrap();
        let taken = String::from_utf8(taken.snapshot.into_inner()).unwrap();
        assert!(!taken.contains("compressing"), "{taken}");
        for on in [true, false, true] {
            admin.turn(TENANT, on).await.expect("turned");
            assert_eq!(admin.of(TENANT).await.unwrap(), (on, false));
            assert_eq!(admin.of(OTHER).await.unwrap(), (false, false));
            assert_eq!(state.compresses(plain, TENANT).await, on);
            for (ns, tenant) in [
                (hipaa, TENANT),
                (theirs, OTHER),
                (theirs, TENANT),
                (plain, OTHER),
                (unknown, TENANT),
                (bootstrap_namespace(), TENANT),
            ] {
                assert!(!state.compresses(ns, tenant).await, "{ns:?} of {tenant:?}");
            }
        }

        let taken = state.clone().build_snapshot().await.unwrap();
        let mut other = ControlStateMachine::new();
        let installed = other.install_snapshot(&taken.meta, taken.snapshot).await;
        installed.expect("installed");
        assert!(other.compresses(plain, TENANT).await, "after a snapshot");
    }

    /// ADR-044 C6: a node that is cut off stops compressing, since it would not hear of it if the
    /// tenant's admin turned it off.
    #[tokio::test(flavor = "multi_thread")]
    async fn not_by_a_copy_that_may_be_old() {
        let admin = admin().await;
        let ns = create(&admin, TENANT, &[]).await;
        admin.turn(TENANT, true).await.expect("on");
        let copy = Current::unconfirmed(Arc::clone(&admin.store));
        assert!(!compresses(&copy, ns, TENANT).await);
        copy.confirm_now().await.expect("confirmed");
        assert!(compresses(&copy, ns, TENANT).await);
        assert!(!compresses(&copy, ns, OTHER).await);
    }

    /// `I-K14`: a tenant to which HIPAA applies cannot turn it on, and if the tag comes later it is
    /// as if it were off. It can always be turned off.
    #[tokio::test(flavor = "multi_thread")]
    async fn never_for_a_tenant_to_which_hipaa_applies() {
        let admin = admin().await;
        let ns = create(&admin, TENANT, &[]).await;
        tag(&admin, OTHER, Hipaa).await;
        let refused = admin.turn(OTHER, true).await.unwrap_err();
        assert_eq!(refused.code(), Code::FailedPrecondition);
        assert!(refused.message().contains(NOT_WITH_HIPAA), "{refused}");
        assert_eq!(admin.of(OTHER).await.unwrap(), (false, true));

        admin.turn(TENANT, true).await.expect("on");
        tag(&admin, TENANT, Gdpr).await;
        assert!(admin.store.state().compresses(ns, TENANT).await);
        tag(&admin, TENANT, Hipaa).await;
        assert!(!admin.store.state().compresses(ns, TENANT).await);
        assert_eq!(admin.of(TENANT).await.unwrap(), (true, true));
        admin.turn(TENANT, false).await.expect("off");
        assert_eq!(admin.of(TENANT).await.unwrap(), (false, true));
    }
}
