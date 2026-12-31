//! What clients may keep on their disks (`I-CC9`, ADR-031 §12 K4, K5).

use std::sync::Arc;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_control::cache_policy::{CachePolicies, InForce, Policies, Setting};
use kiseki_gateway::cache_rules::{CacheRules, CannotTell};
use tonic::Status;

use super::commands::ControlCommand;
use super::current::{Current, CATCH_UP_WAIT, MAX_AGE};
use super::hold_registry::ControlRaftRegistry;
use super::store::OpenRaftControlStore;

/// [`CachePolicies`] over this node's control-plane Raft.
pub(crate) struct CacheAdmin {
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) store: Arc<OpenRaftControlStore>,
}

#[tonic::async_trait]
impl CachePolicies for CacheAdmin {
    async fn ready(&self) -> Result<(), Status> {
        self.registry.leads().await
    }

    async fn policies(&self) -> Result<Policies, Status> {
        let current = self.store.catch_up(CATCH_UP_WAIT).await;
        current.map_err(|e| Status::unavailable(e.to_string()))?;
        Ok(self.store.state().cache_policies().await)
    }

    async fn change(&self, tenant: Option<OrgId>, change: Vec<Setting>) -> Result<(), Status> {
        let cmd = ControlCommand::SetCachePolicy { tenant, change };
        self.registry.at_leader("SetCachePolicy", cmd).await
    }
}

/// What holds by this node's copy of the control plane, which is as recent as the one that says
/// which reads are recorded. A server of one node has none, and neither policies nor tags.
pub(crate) struct ByTheControlPlane(pub(crate) Option<Arc<Current>>);

#[async_trait::async_trait]
impl CacheRules for ByTheControlPlane {
    async fn policy(&self, tenant: OrgId) -> Result<InForce, CannotTell> {
        let Self(Some(copy)) = self else {
            return Ok(InForce::default());
        };
        let state = copy.recent(MAX_AGE).await.map_err(|_| CannotTell)?;
        Ok(state.cache_policies().await.in_force(Some(tenant)))
    }

    async fn may_keep(&self, tenant: OrgId, namespace: NamespaceId) -> Result<bool, CannotTell> {
        let Self(Some(copy)) = self else {
            return Ok(true);
        };
        let state = copy.recent(MAX_AGE).await.map_err(|_| CannotTell)?;
        Ok(state.may_keep(tenant, namespace).await)
    }
}

#[cfg(test)]
mod tests {
    use kiseki_composition::namespace::ComplianceTag::{self, Hipaa};
    use kiseki_control::cache_policy::{Modes, TTL_MOST_MS};
    use kiseki_control::operation_records::RecordsChange;
    use openraft::storage::RaftStateMachine as _;
    use openraft::RaftSnapshotBuilder as _;
    use tonic::Code;

    use super::super::access_keys::tests::{access_keys_from, OTHER, TENANT};
    use super::super::commands::NamespaceFidelity;
    use super::super::state_machine::ControlStateMachine;
    use super::*;

    const fn space(n: u128) -> NamespaceId {
        NamespaceId(uuid::Uuid::from_u128(n))
    }

    async fn admin() -> CacheAdmin {
        let made = access_keys_from(Arc::default()).await;
        CacheAdmin {
            registry: made.registry,
            store: made.store,
        }
    }

    fn made(namespace: NamespaceId, tenant_id: OrgId, tags: &[ComplianceTag]) -> ControlCommand {
        ControlCommand::CreateNamespace {
            namespace_id: namespace.0.to_string(),
            tenant_id,
            shards: Vec::new(),
            fidelity: NamespaceFidelity {
                compliance_tags: tags.to_vec(),
                ..NamespaceFidelity::default()
            },
        }
    }

    /// Set at the leader, it holds at the node, for this tenant and no other.
    #[tokio::test]
    async fn what_an_admin_sets_holds_at_the_node() {
        let admin = admin().await;
        let here = ByTheControlPlane(Some(Current::watch(Arc::clone(&admin.store))));
        assert_eq!(here.policy(TENANT).await, Ok(InForce::default()));

        let few = |of| vec![Setting::MaxBytes(Some(of))];
        admin.change(None, few(5)).await.expect("changed");
        let refused = admin.change(Some(TENANT), few(6)).await;
        let refused = refused.expect_err("above the cluster's");
        assert_eq!(refused.code(), Code::FailedPrecondition);
        assert!(
            refused.message().contains("exceeds_cluster_ceiling"),
            "{refused}"
        );
        admin.change(Some(TENANT), few(4)).await.expect("changed");
        let holds = async |of| here.policy(of).await.map(|holds| holds.max_bytes);
        assert_eq!((holds(TENANT).await, holds(OTHER).await), (Ok(4), Ok(5)));
        let shown = admin.policies().await.expect("shown");
        assert_eq!(shown.level(None).max_bytes, Some(5));
    }

    /// K4: no policy, HIPAA of either, reads on record, and what is not the tenant's.
    #[tokio::test]
    async fn nothing_is_kept_where_a_rule_says_no() {
        let admin = admin().await;
        for command in [
            made(space(1), TENANT, &[]),
            made(space(2), TENANT, &[Hipaa]),
            made(space(3), TENANT, &[]),
            made(space(4), OTHER, &[]),
        ] {
            admin.store.submit(command).await.expect("made");
        }
        let here = ByTheControlPlane(Some(Current::watch(Arc::clone(&admin.store))));
        let submit = |cmd| async { admin.store.submit(cmd).await.expect("carried out") };
        let kept = |tenant, wanted: [bool; 5]| {
            let here = &here;
            async move {
                for (n, wanted) in (1..).zip(wanted) {
                    let told = here.may_keep(tenant, space(n)).await;
                    assert_eq!(told, Ok(wanted), "namespace {n}");
                }
            }
        };
        kept(TENANT, [true, false, true, false, false]).await;
        kept(OTHER, [false, false, false, true, false]).await;

        let records = |change| ControlCommand::SetOperationRecords {
            tenant_id: TENANT,
            change,
        };
        submit(records(RecordsChange::ReadsIn(space(3), true))).await;
        kept(TENANT, [true, false, false, false, false]).await;
        submit(records(RecordsChange::Reads(true))).await;
        kept(TENANT, [false; 5]).await;
        submit(records(RecordsChange::Reads(false))).await;
        submit(records(RecordsChange::First(true))).await;
        kept(TENANT, [false; 5]).await;
        submit(records(RecordsChange::First(false))).await;
        kept(TENANT, [true, false, false, false, false]).await;

        let off = vec![Setting::Enabled(Some(false))];
        admin.change(None, off).await.expect("changed");
        kept(TENANT, [false; 5]).await;
        kept(OTHER, [false; 5]).await;
        let on = vec![Setting::Enabled(None)];
        admin.change(None, on).await.expect("changed");
        let tag = ControlCommand::RecordTenantTags {
            tenant_id: TENANT,
            tags: vec![Hipaa],
        };
        submit(tag).await;
        kept(TENANT, [false; 5]).await;
        kept(OTHER, [false, false, false, true, false]).await;
    }

    /// A node that never knew its copy to be recent does not go by it, and one without a control
    /// plane has the defaults.
    #[tokio::test]
    async fn a_node_that_cannot_tell_says_so() {
        let admin = admin().await;
        admin.store.raft().shutdown().await.expect("ended");
        let here = ByTheControlPlane(Some(Current::unconfirmed(Arc::clone(&admin.store))));
        assert_eq!(here.policy(TENANT).await, Err(CannotTell));
        assert_eq!(here.may_keep(TENANT, space(1)).await, Err(CannotTell));

        let alone = ByTheControlPlane(None);
        assert_eq!(alone.policy(TENANT).await, Ok(InForce::default()));
        assert_eq!(alone.may_keep(TENANT, space(1)).await, Ok(true));
    }

    /// The nodes' logs hold these, so what a version has written the next ones read.
    #[test]
    fn what_a_log_holds_is_read_again() {
        let modes = Modes {
            pinned: true,
            organic: false,
            bypass: true,
        };
        let all = [
            Setting::Enabled(Some(true)),
            Setting::Modes(Some(modes)),
            Setting::MaxBytes(Some(5)),
            Setting::TtlMs(None),
            Setting::Staging(Some(false)),
        ];
        let bytes = [0, 1, 1, 1, 1, 1, 0, 1, 2, 1, 5, 3, 0, 4, 1, 0];
        assert_eq!(postcard::to_allocvec(&all).expect("encoded"), bytes);
    }

    /// A node that gets the state whole has the policies too.
    #[tokio::test]
    async fn a_snapshot_has_the_policies() {
        let admin = admin().await;
        let few = vec![Setting::TtlMs(Some(TTL_MOST_MS - 1))];
        admin.change(None, few.clone()).await.expect("changed");
        let less = vec![Setting::TtlMs(Some(7))];
        admin.change(Some(TENANT), less).await.expect("changed");
        let snapshot = admin.store.state().build_snapshot().await;
        let snapshot = snapshot.expect("a snapshot");
        let mut new = ControlStateMachine::new();
        new.install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .expect("installed");
        let all = new.cache_policies().await;
        assert_eq!(all, admin.policies().await.expect("all"));
        assert_eq!(all.in_force(Some(TENANT)).ttl_ms, 7);
        assert_eq!(all.in_force(Some(OTHER)).ttl_ms, TTL_MOST_MS - 1);
    }
}
