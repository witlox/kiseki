//! ADR-058 D1, D2: S3 access keys. The control-plane Raft has a record of
//! each; the secret is derived from the tenant's root when it is asked for.

use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::OrgId;
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_control::access_keys::{access_key_id, AccessKey, AccessKeyRegistry, NewAccessKey};
use kiseki_control::iam::wall_clock_ms;
use kiseki_gateway::tenant_key_cache::TenantKeyCache;
use tonic::Status;

use super::hold_registry::ControlRaftRegistry;
use super::{ControlCommand, OpenRaftControlStore};

/// How long a list waits for this node to have applied what is committed.
const LIST_WAIT: Duration = Duration::from_secs(5);

/// [`AccessKeyRegistry`] over this node's control-plane Raft and its tenant
/// keys.
pub struct AccessKeys {
    /// Writes the records.
    pub registry: Arc<ControlRaftRegistry>,
    /// Has them.
    pub store: Arc<OpenRaftControlStore>,
    /// Has the tenants' roots.
    pub tenant_keys: Arc<TenantKeyCache>,
}

#[tonic::async_trait]
impl AccessKeyRegistry for AccessKeys {
    async fn ready(&self) -> Result<(), Status> {
        self.registry.leads().await
    }

    async fn prepare(&self, tenant: OrgId) -> Result<NewAccessKey, Status> {
        let mut random = [0; 18];
        aws_lc_rs::rand::fill(&mut random)
            .map_err(|_| Status::internal("no random bytes for an access key"))?;
        let id = access_key_id(random);
        // The keys in memory may outlive a shred by their TTL.
        let root = match self.tenant_keys.key_age(tenant).await {
            Ok(_) => self.tenant_keys.tenant(tenant).await,
            Err(e) => Err(e),
        };
        let secret = root.and_then(|keys| keys.access_key_secret(tenant, &id));
        let secret = secret.map_err(|e| match e {
            DeltaCodecError::TenantShredded => {
                Status::failed_precondition("the tenant's keys were destroyed")
            }
            e => Status::unavailable(format!("the tenant's keys are not to be had: {e}")),
        })?;
        Ok(NewAccessKey { id, secret })
    }

    async fn record(&self, tenant: OrgId, id: &str) -> Result<u64, Status> {
        let issued_ms = wall_clock_ms();
        let cmd = ControlCommand::RecordAccessKey {
            tenant_id: tenant,
            id: id.to_owned(),
            issued_ms,
        };
        self.registry.at_leader("CreateAccessKey", cmd).await?;
        Ok(issued_ms)
    }

    async fn list(&self, tenant: OrgId) -> Result<Vec<AccessKey>, Status> {
        let current = self.store.catch_up(LIST_WAIT).await;
        current.map_err(|e| Status::unavailable(e.to_string()))?;
        Ok(self.store.state().access_keys_of(tenant).await)
    }

    async fn revoke(&self, tenant: OrgId, id: &str) -> Result<(), Status> {
        let cmd = ControlCommand::RevokeAccessKey {
            tenant_id: tenant,
            id: id.to_owned(),
        };
        self.registry.at_leader("RevokeAccessKey", cmd).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use kiseki_control::access_keys::is_access_key_id;
    use kiseki_gateway::tenant_key_cache::{TenantKeyFetcher, TenantKeyMaterial};

    use super::*;

    const NONE: [AccessKey; 0] = [];
    const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));
    const OTHER: OrgId = OrgId(uuid::Uuid::from_u128(8));
    const SHREDDED: OrgId = OrgId(uuid::Uuid::from_u128(9));

    /// A keyserver on which every tenant but one has the same root, until it
    /// is told to shred them all.
    #[derive(Default)]
    struct Roots {
        shredded: std::sync::atomic::AtomicBool,
    }

    #[tonic::async_trait]
    impl TenantKeyFetcher for Roots {
        async fn fetch(&self, tenant: OrgId) -> Result<TenantKeyMaterial, DeltaCodecError> {
            if tenant == SHREDDED || self.shredded.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(DeltaCodecError::TenantShredded);
            }
            TenantKeyMaterial::new(BTreeMap::from([(1, [1; 32])]), [2; 32])
        }
    }

    async fn access_keys() -> AccessKeys {
        access_keys_from(Arc::default()).await
    }

    async fn access_keys_from(roots: Arc<Roots>) -> AccessKeys {
        let listener = kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
        let peers = BTreeMap::from([(1, "127.0.0.1:1".to_owned())]);
        let hook = Arc::new(super::super::NoopApplyHook);
        let registry = listener.registry();
        let store =
            OpenRaftControlStore::new(1, &peers, None, &registry, hook, true, None, None, None);
        let store = store.await.expect("control store").elected().await;
        let store = Arc::new(store);
        let ttl = Duration::from_secs(60);
        AccessKeys {
            registry: Arc::new(ControlRaftRegistry::new(Arc::clone(&store), 1)),
            store,
            tenant_keys: Arc::new(TenantKeyCache::new(roots, Arc::new(|| None), ttl)),
        }
    }

    /// ADR-058 D1, D2, over a real control-plane group of one node.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_access_key_is_there_from_its_record_to_its_revocation() {
        let keys = access_keys().await;
        keys.ready().await.expect("the only node leads");
        let new = keys.prepare(TENANT).await.expect("prepared");
        assert!(is_access_key_id(&new.id), "{}", new.id);
        assert_eq!(new.secret.len(), 40);
        assert_eq!(keys.list(TENANT).await.unwrap(), NONE, "not recorded");

        let issued_ms = keys.record(TENANT, &new.id).await.expect("recorded");
        let id = new.id.clone();
        assert_eq!(
            keys.list(TENANT).await.unwrap(),
            [AccessKey { id, issued_ms }]
        );
        assert!(wall_clock_ms().abs_diff(issued_ms) < 60_000);
        assert_eq!(keys.list(OTHER).await.unwrap(), NONE);
        // Any node can find the secret again from the record and the root.
        let root = keys.tenant_keys.tenant(TENANT).await.unwrap();
        let again = root.access_key_secret(TENANT, &new.id).unwrap();
        assert_eq!(*again, *new.secret);

        assert!(keys.revoke(OTHER, &new.id).await.is_err());
        keys.revoke(TENANT, &new.id).await.expect("revoked");
        assert_eq!(keys.list(TENANT).await.unwrap(), NONE);
    }

    /// Two keys, and two tenants with one root, have nothing in common.
    #[tokio::test(flavor = "multi_thread")]
    async fn every_access_key_has_its_own_secret() {
        let keys = access_keys().await;
        let one = keys.prepare(TENANT).await.expect("prepared");
        let two = keys.prepare(TENANT).await.expect("prepared");
        assert_ne!(one.id, two.id);
        assert_ne!(one.secret, two.secret);
        let root = keys.tenant_keys.tenant(OTHER).await.unwrap();
        let other = root.access_key_secret(OTHER, &one.id).unwrap();
        assert_ne!(*other, *one.secret);
    }

    /// I-K15: there is nothing left to derive a secret from.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_shredded_tenant_gets_no_access_key() {
        let roots = Arc::new(Roots::default());
        let keys = access_keys_from(Arc::clone(&roots)).await;
        let refused = keys.prepare(SHREDDED).await.map(|_| ()).unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        // Also while the node still has the keys in memory.
        keys.tenant_keys.tenant(TENANT).await.expect("in memory");
        roots
            .shredded
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let refused = keys.prepare(TENANT).await.map(|_| ()).unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
    }
}
