//! Whether clients may open a bucket's content themselves (`I-NG6c`, ADR-042 §10.1).

use std::sync::Arc;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_control::crypto_boundary::{Change, CryptoBoundaries, Shown};
use tonic::Status;

use super::commands::ControlCommand;
use super::current::{Current, CATCH_UP_WAIT};
use super::hold_registry::ControlRaftRegistry;
use super::store::OpenRaftControlStore;

/// Why a cluster admin cannot turn it on alone.
pub(super) const POLICY_REQUIRED: &str =
    "crypto_shred_policy_required: the tenant's admin has to set best_effort for this bucket first";

/// Whether clients of `tenant` get keys in `namespace`. `None`: the `copy` may be too old to tell,
/// and a node that is cut off would not hear of it if it ended.
pub(crate) async fn client_decrypts(
    copy: &Current,
    namespace: NamespaceId,
    tenant: OrgId,
) -> Option<bool> {
    if !copy.is_recent() {
        return None;
    }
    let state = copy.store().state();
    Some(state.client_decrypts(namespace, tenant).await)
}

/// [`CryptoBoundaries`] over this node's control-plane Raft.
pub(crate) struct BoundaryAdmin {
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) store: Arc<OpenRaftControlStore>,
}

#[tonic::async_trait]
impl CryptoBoundaries for BoundaryAdmin {
    async fn ready(&self) -> Result<(), Status> {
        self.registry.leads().await
    }

    async fn of(&self, namespace: NamespaceId) -> Result<Shown, Status> {
        let current = self.store.catch_up(CATCH_UP_WAIT).await;
        current.map_err(|e| Status::unavailable(e.to_string()))?;
        let shown = self.store.state().crypto_boundary_of(namespace).await;
        shown.ok_or_else(|| Status::not_found("no such namespace"))
    }

    async fn change(
        &self,
        tenant_id: OrgId,
        namespace: NamespaceId,
        change: Change,
    ) -> Result<(), Status> {
        let cmd = ControlCommand::SetCryptoBoundary {
            tenant_id,
            namespace,
            change,
        };
        self.registry.at_leader("SetCryptoBoundary", cmd).await
    }
}

#[cfg(test)]
mod tests {
    use kiseki_composition::namespace::ComplianceTag::{self, Gdpr, Hipaa};
    use kiseki_control::crypto_boundary::{Against, Boundary};
    use openraft::storage::RaftStateMachine as _;
    use openraft::RaftSnapshotBuilder as _;
    use tonic::Code;
    use uuid::Uuid;

    use super::super::access_keys::tests::{access_keys_from, OTHER, TENANT};
    use super::super::commands::NamespaceFidelity;
    use super::super::state_machine::ControlStateMachine;
    use super::*;
    use Change::{BestEffort, Trusted};

    async fn admin() -> BoundaryAdmin {
        let made = access_keys_from(Arc::default()).await;
        BoundaryAdmin {
            registry: made.registry,
            store: made.store,
        }
    }

    async fn create(admin: &BoundaryAdmin, tenant: OrgId, tags: &[ComplianceTag]) -> NamespaceId {
        let ns = NamespaceId(Uuid::new_v4());
        create_as(admin, ns, tenant, tags).await;
        ns
    }

    async fn create_as(
        admin: &BoundaryAdmin,
        ns: NamespaceId,
        tenant: OrgId,
        tags: &[ComplianceTag],
    ) {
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
    }

    async fn tag(admin: &BoundaryAdmin, tenant_id: OrgId, tag: ComplianceTag) {
        let tags = vec![tag];
        let cmd = ControlCommand::RecordTenantTags { tenant_id, tags };
        let set = admin.registry.at_leader("RecordTenantTags", cmd).await;
        set.expect("tagged");
    }

    async fn turned_on(admin: &BoundaryAdmin, ns: NamespaceId) {
        for change in [BestEffort(true), Trusted(true)] {
            admin.change(TENANT, ns, change).await.expect("on");
        }
    }

    async fn holds(admin: &BoundaryAdmin, ns: NamespaceId) -> bool {
        admin.store.state().client_decrypts(ns, TENANT).await
    }

    /// `I-NG6c`: for one bucket, after both admins have said so, and as long as both do.
    #[tokio::test(flavor = "multi_thread")]
    async fn it_holds_for_the_bucket_that_both_admins_opened() {
        let admin = admin().await;
        let ns = create(&admin, TENANT, &[Gdpr]).await;
        let beside = create(&admin, TENANT, &[]).await;
        let refused = admin.change(TENANT, ns, Trusted(true)).await.unwrap_err();
        assert_eq!(refused.code(), Code::FailedPrecondition);
        assert!(refused.message().contains(POLICY_REQUIRED), "{refused}");
        assert_eq!(admin.of(ns).await.unwrap().set, Boundary::default());
        // Until then a node of the version before can read the snapshots.
        let state = admin.store.state();
        let taken = state.clone().build_snapshot().await.unwrap();
        let taken = String::from_utf8(taken.snapshot.into_inner()).unwrap();
        assert!(!taken.contains("crypto_boundaries"), "{taken}");

        admin
            .change(TENANT, ns, BestEffort(true))
            .await
            .expect("agreed");
        assert!(!holds(&admin, ns).await, "agreed only");
        admin.change(TENANT, ns, Trusted(true)).await.expect("on");
        assert!(holds(&admin, ns).await);
        assert!(!holds(&admin, beside).await);
        assert!(!state.client_decrypts(ns, OTHER).await);
        assert!(!holds(&admin, NamespaceId(Uuid::from_u128(77))).await);

        let taken = state.clone().build_snapshot().await.unwrap();
        let mut other = ControlStateMachine::new();
        let installed = other.install_snapshot(&taken.meta, taken.snapshot).await;
        installed.expect("installed");
        assert!(other.client_decrypts(ns, TENANT).await, "after a snapshot");

        admin
            .change(TENANT, ns, BestEffort(false))
            .await
            .expect("back");
        assert!(!holds(&admin, ns).await);
        admin
            .change(TENANT, ns, BestEffort(true))
            .await
            .expect("agreed");
        assert!(
            !holds(&admin, ns).await,
            "the cluster's admin has to say so again"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn not_by_a_copy_that_may_be_old() {
        let admin = admin().await;
        let ns = create(&admin, TENANT, &[]).await;
        turned_on(&admin, ns).await;
        let copy = Current::unconfirmed(Arc::clone(&admin.store));
        assert_eq!(client_decrypts(&copy, ns, TENANT).await, None);
        copy.confirm_now().await.expect("confirmed");
        assert_eq!(client_decrypts(&copy, ns, TENANT).await, Some(true));
        assert_eq!(client_decrypts(&copy, ns, OTHER).await, Some(false));
    }

    /// B2: HIPAA on any bucket of the tenant rules it out for all of them, since equal content in
    /// two buckets has one key. So it is when the tag comes later.
    #[tokio::test(flavor = "multi_thread")]
    async fn hipaa_anywhere_in_the_tenant_rules_it_out() {
        let admin = admin().await;
        let ns = create(&admin, TENANT, &[]).await;
        turned_on(&admin, ns).await;
        create(&admin, OTHER, &[Hipaa]).await;
        assert!(holds(&admin, ns).await, "another tenant's");
        create(&admin, TENANT, &[Hipaa]).await;
        assert!(!holds(&admin, ns).await);
        let shown = admin.of(ns).await.unwrap();
        assert_eq!(
            (shown.tenant, shown.against),
            (TENANT, Some(Against::Hipaa))
        );
        for change in [BestEffort(true), Trusted(true)] {
            let refused = admin.change(TENANT, ns, change).await.unwrap_err();
            assert_eq!(refused.code(), Code::FailedPrecondition, "{change:?}");
            assert!(
                refused.message().contains(Against::Hipaa.why()),
                "{refused}"
            );
        }
        for change in [Trusted(false), BestEffort(false)] {
            admin.change(TENANT, ns, change).await.expect("off");
        }

        let admin = self::admin().await;
        let ns = create(&admin, TENANT, &[]).await;
        turned_on(&admin, ns).await;
        tag(&admin, TENANT, Hipaa).await;
        assert!(!holds(&admin, ns).await, "the tenant's own tag");
    }

    /// B2: a tenant with a key of its own was promised that nobody opens its data without it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_of_its_own_rules_it_out() {
        let admin = admin().await;
        let ns = create(&admin, TENANT, &[]).await;
        turned_on(&admin, ns).await;
        let cmd = ControlCommand::RecordKeyShare {
            tenant_id: TENANT,
            check: [1; 32],
            at_ms: 1,
        };
        let recorded = admin.registry.at_leader("RecordKeyShare", cmd).await;
        recorded.expect("recorded");
        assert!(!holds(&admin, ns).await);
        assert_eq!(admin.of(ns).await.unwrap().against, Some(Against::OwnKey));
        let refused = admin.change(TENANT, ns, Trusted(true)).await.unwrap_err();
        assert!(
            refused.message().contains(Against::OwnKey.why()),
            "{refused}"
        );
    }

    /// `I-T1`: the entry says whose bucket it was thought to be.
    #[tokio::test(flavor = "multi_thread")]
    async fn not_for_a_bucket_of_another_tenant() {
        let admin = admin().await;
        let ns = create(&admin, OTHER, &[]).await;
        assert!(admin.change(TENANT, ns, BestEffort(true)).await.is_err());
        assert_eq!(admin.of(ns).await.unwrap().set, Boundary::default());
        // Nor for the cluster's own, where nobody is the tenant's admin.
        let ns = NamespaceId::AUDIT_SEGMENTS;
        create_as(&admin, ns, OrgId::CLUSTER, &[]).await;
        assert!(admin.of(ns).await.is_ok());
        let refused = admin.change(OrgId::CLUSTER, ns, BestEffort(true)).await;
        assert!(refused.is_err());
        let nowhere = admin.of(NamespaceId(Uuid::from_u128(78))).await;
        assert_eq!(nowhere.unwrap_err().code(), Code::NotFound);
    }
}
