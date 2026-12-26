//! ADR-058 D1, D2: S3 access keys. The control-plane Raft has a record of
//! each; the secret is derived from the tenant's root when it is asked for.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use kiseki_common::ids::OrgId;
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_control::access_keys::{
    access_key_id, is_access_key_id, AccessKey, AccessKeyRegistry, NewAccessKey,
};
use kiseki_control::iam::wall_clock_ms;
use kiseki_gateway::s3_identity::{FoundKey, KeysUnavailable};
use kiseki_gateway::tenant_key_cache::TenantKeyCache;
use tokio::time::Instant;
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

/// ADR-058 D5: how old this node's copy of the access keys may be. A node that
/// is cut off takes a revoked key no longer than this.
const ACCESS_KEY_STATE_MAX_AGE: Duration = Duration::from_secs(60);

/// How often the age is set back while nobody asks.
const CONFIRM_EVERY: Duration = Duration::from_secs(10);

/// The least time between two confirmations: anybody can ask for a key that
/// does not exist.
const CONFIRM_PAUSE: Duration = Duration::from_secs(1);

/// The access keys as the S3 listener looks them up (ADR-058 D5), in what
/// this node has applied of the control plane.
pub struct S3Keys(Arc<Lookup>);

struct Lookup {
    store: Arc<OpenRaftControlStore>,
    tenant_keys: Arc<TenantKeyCache>,
    confirmed: Confirmed,
}

impl S3Keys {
    /// Looks in `store`, and keeps confirming that it is current as long as
    /// this is there. Needs a Tokio runtime.
    #[must_use]
    pub fn new(store: Arc<OpenRaftControlStore>, tenant_keys: Arc<TenantKeyCache>) -> Self {
        let lookup = Arc::new(Lookup {
            store,
            tenant_keys,
            confirmed: Confirmed::default(),
        });
        let watched = Arc::downgrade(&lookup);
        tokio::spawn(async move {
            while let Some(lookup) = watched.upgrade() {
                lookup.confirm(Instant::now()).await;
                drop(lookup);
                tokio::time::sleep(CONFIRM_EVERY).await;
            }
        });
        Self(lookup)
    }
}

impl Lookup {
    async fn confirm(&self, since: Instant) -> bool {
        let current = || async { self.store.catch_up(LIST_WAIT).await.is_ok() };
        self.confirmed.since(since, current).await
    }

    /// As [`Self::confirm`], to the end also if the client hangs up: others
    /// wait for the same answer.
    async fn confirm_now(self: &Arc<Self>) -> Result<(), KeysUnavailable> {
        let (lookup, now) = (Arc::clone(self), Instant::now());
        let asked = tokio::spawn(async move { lookup.confirm(now).await });
        matches!(asked.await, Ok(true))
            .then_some(())
            .ok_or(KeysUnavailable)
    }
}

#[tonic::async_trait]
impl kiseki_gateway::s3_identity::AccessKeys for S3Keys {
    async fn find(&self, id: &str) -> Result<Option<FoundKey>, KeysUnavailable> {
        let lookup = &self.0;
        // Nobody ever got another.
        if !is_access_key_id(id) {
            return Ok(None);
        }
        if !lookup.confirmed.is_recent() {
            lookup.confirm_now().await?;
        }
        let state = lookup.store.state();
        let mut tenant = state.access_key_tenant(id).await;
        if tenant.is_none() {
            // It may be so new that this node has not heard of it.
            lookup.confirm_now().await?;
            tenant = state.access_key_tenant(id).await;
        }
        let Some(tenant) = tenant else {
            return Ok(None);
        };
        let keys = lookup.tenant_keys.tenant(tenant).await;
        match keys.and_then(|keys| keys.access_key_secret(tenant, id)) {
            Ok(secret) => Ok(Some((secret, tenant))),
            Err(DeltaCodecError::TenantShredded) => Ok(None),
            Err(e) => {
                tracing::warn!(error = %e, "S3: the secret of an access key is not to be had");
                Err(KeysUnavailable)
            }
        }
    }
}

/// When this node's copy was last known to be current.
#[derive(Default)]
struct Confirmed {
    /// When the last confirmation that succeeded began.
    as_of: Mutex<Option<Instant>>,
    /// When the last one began, and whether it succeeded.
    last: tokio::sync::Mutex<Option<(Instant, bool)>>,
}

impl Confirmed {
    fn is_recent(&self) -> bool {
        let as_of = *self.as_of.lock().unwrap_or_else(PoisonError::into_inner);
        as_of.is_some_and(|t| t.elapsed() <= ACCESS_KEY_STATE_MAX_AGE)
    }

    /// Whether the copy was confirmed by an `ask` that began at `came` or
    /// later. All who wait share one.
    async fn since<F>(&self, came: Instant, ask: impl FnOnce() -> F) -> bool
    where
        F: Future<Output = bool>,
    {
        let mut last = self.last.lock().await;
        if let Some((began, confirmed)) = *last {
            if began >= came {
                return confirmed;
            }
            tokio::time::sleep_until(began + CONFIRM_PAUSE).await;
        }
        let began = Instant::now();
        let confirmed = ask().await;
        *last = Some((began, confirmed));
        if confirmed {
            *self.as_of.lock().unwrap_or_else(PoisonError::into_inner) = Some(began);
        }
        confirmed
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use kiseki_gateway::s3_identity::AccessKeys as _;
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
        let s3 = S3Keys::new(Arc::clone(&keys.store), Arc::new(cache));
        let new = keys.prepare(TENANT).await.expect("prepared");
        assert_eq!(s3.find(&new.id).await, Ok(None), "not recorded");
        assert_eq!(s3.find("AKIAIOSFODNN7EXAMPLE").await, Ok(None));
        keys.record(TENANT, &new.id).await.expect("recorded");
        let found = s3.find(&new.id).await.expect("answered");
        assert_eq!(found, Some((new.secret.clone(), TENANT)));

        roots
            .shredded
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // I-K15: a node keeps a tenant's keys for its TTL and no longer.
        assert!(s3.find(&new.id).await.expect("answered").is_some());
        late.store(60, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(s3.find(&new.id).await, Ok(None), "shredded");
        roots
            .shredded
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(s3.find(&new.id).await.expect("answered").is_some());
        keys.revoke(TENANT, &new.id).await.expect("revoked");
        assert_eq!(s3.find(&new.id).await, Ok(None), "revoked");
    }

    /// D5: a node that cannot find out whether its copy is current says so. It
    /// neither serves a key from it nor calls a key unknown.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_that_is_cut_off_answers_for_no_key() {
        let keys = access_keys().await;
        let new = keys.prepare(TENANT).await.expect("prepared");
        keys.record(TENANT, &new.id).await.expect("recorded");
        let none = keys.prepare(TENANT).await.expect("prepared");
        keys.store.raft().shutdown().await.expect("shut down");
        let state = keys.store.state();
        assert_eq!(state.access_key_tenant(&new.id).await, Some(TENANT));
        let s3 = S3Keys::new(Arc::clone(&keys.store), Arc::clone(&keys.tenant_keys));
        assert_eq!(s3.find(&new.id).await, Err(KeysUnavailable));
        assert_eq!(s3.find(&none.id).await, Err(KeysUnavailable));
    }

    /// D5: a copy is good for a minute from when its confirmation began, and
    /// one that never was confirmed is not good at all.
    #[tokio::test(start_paused = true)]
    async fn a_copy_of_the_keys_is_good_for_a_minute() {
        let confirmed = Confirmed::default();
        assert!(!confirmed.is_recent());
        assert!(!confirmed.since(Instant::now(), || async { false }).await);
        assert!(!confirmed.is_recent());
        let slow = || async {
            tokio::time::sleep(Duration::from_secs(4)).await;
            true
        };
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(confirmed.since(Instant::now(), slow).await);
        tokio::time::advance(Duration::from_secs(56)).await;
        assert!(confirmed.is_recent());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(!confirmed.is_recent());
    }

    /// D5: a hundred who ask for keys that do not exist cost one question,
    /// and the next question waits for a second to pass.
    #[tokio::test(start_paused = true)]
    async fn who_asks_at_the_same_time_shares_the_answer() {
        let confirmed = Arc::new(Confirmed::default());
        let asked = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let ask = |answer: bool| {
            let (confirmed, asked) = (Arc::clone(&confirmed), Arc::clone(&asked));
            let came = Instant::now();
            tokio::spawn(async move {
                let one = || async {
                    asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    answer
                };
                confirmed.since(came, one).await
            })
        };
        let began = Instant::now();
        for one in (0..100).map(|_| ask(true)).collect::<Vec<_>>() {
            assert!(one.await.unwrap());
        }
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(began.elapsed() < CONFIRM_PAUSE);
        // Who comes later is not answered from before: a new key may be there.
        for one in (0..100).map(|_| ask(false)).collect::<Vec<_>>() {
            assert!(!one.await.unwrap());
        }
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(began.elapsed() >= CONFIRM_PAUSE);
    }
}
