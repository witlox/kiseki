//! How long a read pin of a namespace may last (`I-V4`, ADR-060 D2).

use std::sync::Arc;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_control::read_pins::PinLimits;
use tonic::Status;

use super::commands::ControlCommand;
use super::current::CATCH_UP_WAIT;
use super::hold_registry::ControlRaftRegistry;
use super::store::OpenRaftControlStore;

/// What is said of another tenant's namespace, and of one that is not there (`I-T1`).
pub(super) const NOT_THERE: &str = "the tenant has no such namespace";

/// [`PinLimits`] over this node's control-plane Raft.
pub(crate) struct PinAdmin {
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) store: Arc<OpenRaftControlStore>,
}

#[tonic::async_trait]
impl PinLimits for PinAdmin {
    async fn ready(&self) -> Result<(), Status> {
        self.registry.leads().await
    }

    async fn longest(&self, tenant: OrgId, namespace: NamespaceId) -> Result<Option<u64>, Status> {
        let current = self.store.catch_up(CATCH_UP_WAIT).await;
        current.map_err(|e| Status::unavailable(e.to_string()))?;
        let longest = self.store.state().longest_pin(tenant, namespace).await;
        longest.ok_or_else(|| Status::failed_precondition(NOT_THERE))
    }

    async fn set_longest(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        longest_ms: Option<u64>,
    ) -> Result<(), Status> {
        let cmd = ControlCommand::SetLongestPin {
            tenant_id: tenant,
            namespace,
            longest_ms,
        };
        self.registry.at_leader("SetLongestPin", cmd).await
    }
}

#[cfg(test)]
mod tests {
    use openraft::storage::RaftStateMachine as _;
    use openraft::RaftSnapshotBuilder as _;
    use tonic::Code;
    use uuid::Uuid;

    use super::super::access_keys::tests::{access_keys_from, OTHER, TENANT};
    use super::super::commands::NamespaceFidelity;
    use super::super::state_machine::ControlStateMachine;
    use super::*;

    async fn admin() -> PinAdmin {
        let made = access_keys_from(Arc::default()).await;
        PinAdmin {
            registry: made.registry,
            store: made.store,
        }
    }

    async fn create(admin: &PinAdmin, tenant: OrgId) -> NamespaceId {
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

    /// `I-V4`: what the tenant's admin sets is what the gateway goes by, in that namespace
    /// only, also on a node that takes a snapshot.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_is_set_is_what_the_gateway_goes_by() {
        let admin = admin().await;
        let (ns, beside) = (create(&admin, TENANT).await, create(&admin, TENANT).await);
        let of = |ns| {
            let store = Arc::clone(&admin.store);
            async move {
                store
                    .state()
                    .staleness_terms(ns, TENANT)
                    .await
                    .longest_pin_ms
            }
        };
        for longest_ms in [Some(0), Some(7), None, Some(9)] {
            let set = admin.set_longest(TENANT, ns, longest_ms).await;
            set.expect("set");
            assert_eq!(admin.longest(TENANT, ns).await.unwrap(), longest_ms);
            assert_eq!((of(ns).await, of(beside).await), (longest_ms, None));
        }

        let taken = admin.store.state().clone().build_snapshot().await.unwrap();
        let mut other = ControlStateMachine::new();
        let installed = other.install_snapshot(&taken.meta, taken.snapshot).await;
        installed.expect("installed");
        let terms = other.staleness_terms(ns, TENANT).await;
        assert_eq!(terms.longest_pin_ms, Some(9));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_tenants_namespace_is_as_one_that_is_not_there() {
        let admin = admin().await;
        let theirs = create(&admin, OTHER).await;
        for ns in [theirs, NamespaceId(Uuid::from_u128(77))] {
            let refused = [
                admin.set_longest(TENANT, ns, Some(0)).await.unwrap_err(),
                admin.longest(TENANT, ns).await.unwrap_err(),
            ];
            for refused in refused {
                assert_eq!(refused.code(), Code::FailedPrecondition);
                assert!(refused.message().contains(NOT_THERE), "{refused}");
            }
        }
        assert_eq!(admin.longest(OTHER, theirs).await.unwrap(), None);
    }
}
