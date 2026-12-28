//! ADR-058 D1, D2: S3 access keys. The control-plane Raft has a record of
//! each; the secret is derived from the tenant's root when it is asked for.

use std::sync::Arc;

use kiseki_common::ids::OrgId;
use kiseki_common::rights::Requester;
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_control::access_keys::{
    access_key_id, is_access_key_id, is_session_key_id, AccessKey, AccessKeyRegistry, NewAccessKey,
};
use kiseki_control::control_audit::ControlAuditRecorder;
use kiseki_control::iam::wall_clock_ms;
use kiseki_gateway::s3_identity::{FoundKey, GivenKey, Heard, NoKey, NotGiven};
use kiseki_gateway::tenant_key_cache::TenantKeyCache;
use tonic::Status;

use super::current::{Current, CATCH_UP_WAIT};
use super::hold_registry::ControlRaftRegistry;
use super::rights::KeptRights;
use super::sessions::unix_seconds;
use super::{ControlCommand, OpenRaftControlStore};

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
        let current = self.store.catch_up(CATCH_UP_WAIT).await;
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

/// The access keys as the S3 listener looks them up (ADR-058 D5), in what
/// this node has applied of the control plane.
pub struct S3Keys {
    pub(super) copy: Arc<Current>,
    pub(super) tenant_keys: Arc<TenantKeyCache>,
    /// Knows the tenants' identity providers.
    pub(super) kept: Arc<KeptRights>,
    pub(super) audit: Arc<dyn ControlAuditRecorder>,
    pub(super) seen: super::tickets::Seen,
}

impl S3Keys {
    /// Looks in `copy`.
    #[must_use]
    pub(crate) fn new(
        copy: Arc<Current>,
        tenant_keys: Arc<TenantKeyCache>,
        kept: Arc<KeptRights>,
        audit: Arc<dyn ControlAuditRecorder>,
    ) -> Self {
        Self {
            copy,
            tenant_keys,
            kept,
            audit,
            seen: super::tickets::Seen::default(),
        }
    }
}

#[tonic::async_trait]
impl kiseki_gateway::s3_identity::AccessKeys for S3Keys {
    async fn find(&self, id: &str, session: Option<&str>) -> Result<FoundKey, NoKey> {
        if let Some(session) = session {
            return self.in_session(id, session, unix_seconds).await;
        }
        // Nobody ever got another.
        if !is_access_key_id(id) {
            let of_a_session = is_session_key_id(id);
            return Err(if of_a_session {
                NoKey::Token
            } else {
                NoKey::Unknown
            });
        }
        let state = self.copy.recent(super::current::MAX_AGE).await;
        let state = state.map_err(|_| NoKey::Unavailable)?;
        let mut tenant = state.access_key_tenant(id).await;
        if tenant.is_none() {
            // It may be so new that this node has not heard of it.
            let now = self.copy.confirm_now().await;
            now.map_err(|_| NoKey::Unavailable)?;
            tenant = state.access_key_tenant(id).await;
        }
        let tenant = tenant.ok_or(NoKey::Unknown)?;
        let keys = self.tenant_keys.tenant(tenant).await;
        match keys.and_then(|keys| keys.access_key_secret(tenant, id)) {
            // It says whose tenant it is, and not who uses it (ADR-059 D3).
            Ok(secret) => Ok((secret, Requester::unidentified(tenant))),
            Err(DeltaCodecError::TenantShredded) => Err(NoKey::Unknown),
            Err(e) => {
                tracing::warn!(error = %e, "S3: the secret of an access key is not to be had");
                Err(NoKey::Unavailable)
            }
        }
    }

    async fn hear(&self) -> Result<Heard, NotGiven> {
        // Now, and not within a minute: a key that was taken away makes no session, and one
        // that a node made would count wherever this change is known.
        let latest = self.heard_the_latest().await;
        latest.map_err(|_| NotGiven::Unavailable)?;
        Ok(Heard::the_latest())
    }

    async fn give(
        &self,
        _: Heard,
        tenant: OrgId,
        token: &str,
        seconds: Option<u64>,
    ) -> Result<GivenKey, NotGiven> {
        self.give_session(tenant, token, seconds, unix_seconds)
            .await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use kiseki_gateway::s3_identity::AccessKeys as _;
    use kiseki_gateway::tenant_key_cache::{TenantKeyFetcher, TenantKeyMaterial};

    use super::*;

    const NONE: [AccessKey; 0] = [];
    pub(in crate::cluster_control) const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));
    pub(in crate::cluster_control) const OTHER: OrgId = OrgId(uuid::Uuid::from_u128(8));
    const SHREDDED: OrgId = OrgId(uuid::Uuid::from_u128(9));

    /// A keyserver on which every tenant but one has the same root, until it
    /// is told to shred them all.
    #[derive(Default)]
    pub(crate) struct Roots {
        pub(in crate::cluster_control) shredded: std::sync::atomic::AtomicBool,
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

    /// What the S3 listener asks, over the keys of `keys`.
    fn listener(keys: &AccessKeys, cache: Arc<TenantKeyCache>) -> S3Keys {
        let copy = Current::watch(Arc::clone(&keys.store));
        let kept = KeptRights::new(Arc::clone(&copy), Arc::clone(&cache) as _, None);
        S3Keys::new(copy, cache, Arc::new(kept), Arc::new(Unrecorded))
    }

    /// Nothing here gives a session.
    struct Unrecorded;

    #[tonic::async_trait]
    impl ControlAuditRecorder for Unrecorded {
        async fn commit(
            &self,
            _: &str,
            action: &kiseki_control::control_audit::ControlAuditAction,
            _: &kiseki_control::control_audit::AuditPhase,
        ) -> Result<(), Status> {
            panic!("{action:?}");
        }
    }

    async fn access_keys() -> AccessKeys {
        access_keys_from(Arc::default()).await
    }

    pub(crate) async fn access_keys_from(roots: Arc<Roots>) -> AccessKeys {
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

    /// ADR-058 D5, over a real group: a key that was just made is found, a
    /// revoked one is not, nor one whose tenant was shredded.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_s3_listener_finds_the_keys_there_are() {
        let roots = Arc::new(Roots::default());
        let keys = access_keys_from(Arc::clone(&roots)).await;
        let late = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (ttl, clock) = (Duration::from_secs(60), Arc::clone(&late));
        let cache = TenantKeyCache::new(roots.clone(), Arc::new(|| None), ttl).with_clock(
            Arc::new(move || {
                let late = clock.load(std::sync::atomic::Ordering::SeqCst);
                std::time::Instant::now() + Duration::from_secs(late)
            }),
        );
        let s3 = listener(&keys, Arc::new(cache));
        let find = async |id: &str| s3.find(id, None).await;
        let there = |found: Result<FoundKey, NoKey>| found.is_ok();
        let new = keys.prepare(TENANT).await.expect("prepared");
        assert_eq!(find(&new.id).await, Err(NoKey::Unknown), "not recorded");
        assert_eq!(find("AKIAIOSFODNN7EXAMPLE").await, Err(NoKey::Unknown));
        keys.record(TENANT, &new.id).await.expect("recorded");
        let found = (new.secret.clone(), Requester::unidentified(TENANT));
        assert_eq!(find(&new.id).await, Ok(found));

        roots
            .shredded
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // I-K15: a node keeps a tenant's keys for its TTL and no longer.
        assert!(there(find(&new.id).await));
        late.store(60, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(find(&new.id).await, Err(NoKey::Unknown), "shredded");
        roots
            .shredded
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(there(find(&new.id).await));
        keys.revoke(TENANT, &new.id).await.expect("revoked");
        assert_eq!(find(&new.id).await, Err(NoKey::Unknown), "revoked");
    }

    /// D5: a node that cannot find out whether its copy is current says so. It
    /// neither serves a key from it nor calls a key unknown.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_that_is_cut_off_answers_for_no_key() {
        let keys = access_keys().await;
        let new = keys.prepare(TENANT).await.expect("prepared");
        keys.record(TENANT, &new.id).await.expect("recorded");
        let none = keys.prepare(TENANT).await.expect("prepared");
        let recent = listener(&keys, Arc::clone(&keys.tenant_keys));
        assert!(recent.find(&new.id, None).await.is_ok());
        keys.store.raft().shutdown().await.expect("shut down");
        // What it knew a moment ago is good, but there may be a new key by now.
        assert!(recent.find(&new.id, None).await.is_ok());
        let unavailable = Err(NoKey::Unavailable);
        assert_eq!(recent.find(&none.id, None).await, unavailable);
        let state = keys.store.state();
        assert_eq!(state.access_key_tenant(&new.id).await, Some(TENANT));
        let s3 = listener(&keys, Arc::clone(&keys.tenant_keys));
        assert_eq!(s3.find(&new.id, None).await, unavailable);
        assert_eq!(s3.find(&none.id, None).await, unavailable);
    }
}
