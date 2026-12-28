//! What the records of a tenant have to be like (`I-NG7`).

use std::sync::Arc;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_gateway::recording::{Demand, Demands};

use crate::cluster_control::current::{Current, MAX_AGE};

/// By this node's copy of the control plane, which is as recent as the one that the rights are
/// judged by. While it may be older, everything is recorded, and first. A server of one node
/// has none, and no tags.
pub struct ByTheControlPlane(pub Option<Arc<Current>>);

#[async_trait::async_trait]
impl Demands for ByTheControlPlane {
    async fn of(&self, tenant: OrgId) -> Demand {
        let Self(Some(copy)) = self else {
            return Demand::default();
        };
        // Before the request is judged: that may bring the copy up to date, and let it through.
        let Ok(state) = copy.recent(MAX_AGE).await else {
            return Demand {
                first: true,
                reads: true,
            };
        };
        let (first, reads) = state.records_wanted(tenant).await;
        Demand { first, reads }
    }

    async fn reads_in(&self, tenant: OrgId, namespace: NamespaceId) -> bool {
        let Self(Some(copy)) = self else {
            return false;
        };
        let Ok(state) = copy.recent(MAX_AGE).await else {
            return true;
        };
        // A namespace that this copy has not heard of is held to the strictest.
        state.staleness_terms(namespace, tenant).await.has_hipaa
            || state.reads_are_recorded_in(namespace).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use kiseki_composition::namespace::ComplianceTag::{self, Gdpr, Hipaa};
    use uuid::Uuid;

    use super::*;
    use crate::cluster_control::commands::{ControlCommand, NamespaceFidelity};
    use crate::cluster_control::OpenRaftControlStore;

    const fn tenant(n: u128) -> OrgId {
        OrgId(Uuid::from_u128(n))
    }

    const fn space(n: u128) -> NamespaceId {
        NamespaceId(Uuid::from_u128(n))
    }

    /// ADR-009, 2026-12-28: reads are recorded where the tenant or the namespace has a HIPAA
    /// tag, and no other tag asks for it.
    #[tokio::test]
    async fn a_hipaa_tag_has_reads_recorded() {
        let listener = kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
        let alone = BTreeMap::from([(1, "127.0.0.1:1".to_owned())]);
        let registry = listener.registry();
        let hook = Arc::new(crate::cluster_control::NoopApplyHook);
        let store =
            OpenRaftControlStore::new(1, &alone, None, &registry, hook, true, None, None, None);
        let store = store.await.expect("control store").elected().await;
        let made = |namespace: NamespaceId, tenant_id, compliance_tags: Vec<ComplianceTag>| {
            ControlCommand::CreateNamespace {
                namespace_id: namespace.0.to_string(),
                tenant_id,
                shards: Vec::new(),
                fidelity: NamespaceFidelity {
                    compliance_tags,
                    ..NamespaceFidelity::default()
                },
            }
        };
        let tags = |tenant_id, tags| ControlCommand::RecordTenantTags { tenant_id, tags };
        for command in [
            tags(tenant(7), vec![Hipaa]),
            tags(tenant(8), vec![Gdpr]),
            made(space(1), tenant(7), vec![]),
            made(space(2), tenant(8), vec![Hipaa]),
            made(space(3), tenant(8), vec![Gdpr]),
        ] {
            store.submit(command).await.expect("carried out");
        }
        let demands = ByTheControlPlane(Some(Current::watch(Arc::new(store))));
        assert!(demands.of(tenant(7)).await.reads);
        assert!(!demands.of(tenant(8)).await.reads);
        let reads = [(7, 1, true), (8, 2, true), (8, 3, false), (8, 4, true)];
        for (whose, which, wanted) in reads {
            let told = demands.reads_in(tenant(whose), space(which)).await;
            assert_eq!(told, wanted, "namespace {which}");
        }
        // A server of one node has no tags.
        let alone = ByTheControlPlane(None);
        assert!(!alone.of(tenant(7)).await.reads);
        assert!(!alone.reads_in(tenant(7), space(1)).await);
    }
}
