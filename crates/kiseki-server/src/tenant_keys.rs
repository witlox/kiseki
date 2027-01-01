//! Where this node's tenant keys come from (GH #332 phase 5a): the
//! fetchers behind the gateway's `TenantKeyCache`.
//!
//! Follows the master key's source (`master_key.rs`):
//! - **Keyserver:** `EnsureTenantKeys` on the keyserver's tenant key
//!   group, which creates a tenant's keys on first use.
//! - **Development** (`KISEKI_DEV_INSECURE_MASTER_KEY=1`, no keyserver):
//!   keys derived from a fixed public constant and the tenant id. Anyone
//!   can recompute them; development only, behind the same flag as the
//!   development master key (#109).
//! - **Unconfigured:** every fetch is `KeyUnavailable`, so no tenant data
//!   is sealed or opened (fail closed).

use std::collections::BTreeMap;
use std::sync::Arc;

use aws_lc_rs::hkdf;
use kiseki_common::ids::OrgId;
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_gateway::tenant_key_cache::{TenantKeyFetcher, TenantKeyMaterial};
use kiseki_keymanager::keyserver_client::{ensure_tenant_keys, KeyserverClientConfig};
use kiseki_keymanager::tenant_keys::TenantKeys;
use kiseki_keymanager::KeyManagerError;

use crate::master_key::MasterKeySource;
use crate::own_keys::known::{may_be, CannotTell, Known, When};
use crate::own_keys::OwnKeys;

/// The fetcher for `source`. `own` opens the shares of tenants with a key of their own, and `known`
/// says which there are.
#[must_use]
pub fn fetcher_for(
    source: &MasterKeySource,
    own: Option<Arc<OwnKeys>>,
    known: Arc<dyn Known>,
) -> Arc<dyn TenantKeyFetcher> {
    match source {
        MasterKeySource::Keyserver(cfg) => Arc::new(KeyserverFetcher {
            group: cfg.clone(),
            own,
            known,
        }),
        MasterKeySource::DevInsecure => Arc::new(DevInsecureFetcher),
        MasterKeySource::Unconfigured(_) => Arc::new(Unconfigured),
    }
}

/// `KISEKI_TENANT_KEY_TTL_SECS` (I-K15; clamped by the cache).
#[must_use]
pub fn ttl_from_env() -> std::time::Duration {
    std::env::var("KISEKI_TENANT_KEY_TTL_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(
            kiseki_gateway::tenant_key_cache::DEFAULT_TTL,
            std::time::Duration::from_secs,
        )
}

struct KeyserverFetcher {
    group: KeyserverClientConfig,
    /// `None`: this node may ask no provider.
    own: Option<Arc<OwnKeys>>,
    known: Arc<dyn Known>,
}

impl KeyserverFetcher {
    /// Whether the nodes know of what the keyserver says.
    async fn is_known(&self, keys: &TenantKeys) -> bool {
        // Where no provider is asked, the control plane must not hold up every tenant's keys.
        let when = if self.own.is_some() {
            When::Recent
        } else {
            When::AsItIs
        };
        let tenant = keys.tenant();
        match may_be(self.known.as_ref(), tenant, keys.own(), when).await {
            Ok(true) => true,
            Ok(false) => {
                tracing::error!(tenant = %tenant.0, "the keyserver gave keys with a share that the tenant's admin has not recorded, or with none: they are not used");
                false
            }
            Err(CannotTell) => {
                tracing::debug!(tenant = %tenant.0, "the control plane does not say which share the tenant has");
                false
            }
        }
    }

    async fn used(&self, keys: &TenantKeys) -> Result<TenantKeyMaterial, DeltaCodecError> {
        if !self.is_known(keys).await {
            return Err(DeltaCodecError::KeyUnavailable);
        }
        if keys.own().is_some() {
            // What there is are halves of keys.
            let Some(own) = &self.own else {
                tracing::warn!(tenant = %keys.tenant().0, "the tenant has a key of its own, and KISEKI_KMS_HOSTS permits no host");
                return Err(DeltaCodecError::KeyUnavailable);
            };
            return own.whole(keys).await;
        }
        let root = keys.unwrap_root().map_err(|e| {
            tracing::error!(tenant = ?keys.tenant(), error = %e, "tenant root does not unwrap under its KEK");
            DeltaCodecError::KeyUnavailable
        })?;
        TenantKeyMaterial::from_parts(keys.keks(), &root)
    }
}

#[async_trait::async_trait]
impl TenantKeyFetcher for KeyserverFetcher {
    async fn fetch(&self, tenant: OrgId) -> Result<TenantKeyMaterial, DeltaCodecError> {
        if self.own.as_ref().is_some_and(|own| !own.asks(tenant)) {
            return Err(DeltaCodecError::KeyUnavailable);
        }
        let answer = ensure_tenant_keys(&self.group, tenant).await;
        self.judged(tenant, answer).await
    }
}

impl KeyserverFetcher {
    /// What the key group's answer about `tenant` comes to, which also says whether it is asked
    /// again at once.
    async fn judged(
        &self,
        tenant: OrgId,
        answer: Result<TenantKeys, KeyManagerError>,
    ) -> Result<TenantKeyMaterial, DeltaCodecError> {
        let used = match answer {
            Ok(keys) => self.used(&keys).await,
            Err(KeyManagerError::TenantShredded) => Err(DeltaCodecError::TenantShredded),
            Err(_) => Err(DeltaCodecError::KeyUnavailable),
        };
        if let Some(own) = &self.own {
            match used {
                Err(DeltaCodecError::TenantShredded) => own.forget(tenant),
                _ => own.can_use(tenant, used.is_ok()),
            }
        }
        used
    }
}

/// The public development constant tenant keys are derived from.
const DEV_INSECURE_TENANT_SEED: [u8; 32] = [0x43; 32];

fn dev_derive(tenant: OrgId, label: &[u8]) -> [u8; 32] {
    struct Len32;
    impl hkdf::KeyType for Len32 {
        fn len(&self) -> usize {
            32
        }
    }
    let prk =
        hkdf::Salt::new(hkdf::HKDF_SHA256, tenant.0.as_bytes()).extract(&DEV_INSECURE_TENANT_SEED);
    let mut out = [0u8; 32];
    prk.expand(&[label], Len32)
        .and_then(|okm| okm.fill(&mut out))
        .expect("HKDF-SHA256 expand to 32 bytes cannot fail");
    out
}

struct DevInsecureFetcher;

#[async_trait::async_trait]
impl TenantKeyFetcher for DevInsecureFetcher {
    async fn fetch(&self, tenant: OrgId) -> Result<TenantKeyMaterial, DeltaCodecError> {
        TenantKeyMaterial::new(
            BTreeMap::from([(1, dev_derive(tenant, b"kiseki dev-insecure tenant kek v1"))]),
            dev_derive(tenant, b"kiseki dev-insecure tenant root v1"),
        )
    }
}

struct Unconfigured;

#[async_trait::async_trait]
impl TenantKeyFetcher for Unconfigured {
    async fn fetch(&self, _tenant: OrgId) -> Result<TenantKeyMaterial, DeltaCodecError> {
        Err(DeltaCodecError::KeyUnavailable)
    }
}

#[cfg(test)]
mod tests {
    use kiseki_keymanager::internal_provider::InternalProvider;
    use kiseki_keymanager::provider::TenantKmsProvider as _;
    use kiseki_keymanager::tenant_keys::root_aad;

    use super::*;

    const A: OrgId = OrgId(uuid::Uuid::from_u128(1));
    const B: OrgId = OrgId(uuid::Uuid::from_u128(2));

    #[tokio::test]
    async fn dev_keys_are_stable_per_tenant_and_differ_between_tenants() {
        let f = DevInsecureFetcher;
        let (a1, a2, b) = (
            f.fetch(A).await.unwrap(),
            f.fetch(A).await.unwrap(),
            f.fetch(B).await.unwrap(),
        );
        assert_eq!(a1.root(), a2.root());
        assert_ne!(a1.root(), b.root());
        assert_ne!(a1.current_kek().material(), b.current_kek().material());
        assert_ne!(a1.root(), a1.current_kek().material());
    }

    #[tokio::test]
    async fn an_unconfigured_node_has_no_tenant_keys() {
        let known = crate::own_keys::known::ByTheControlPlane(None);
        let f = fetcher_for(
            &MasterKeySource::Unconfigured("test".into()),
            None,
            Arc::new(known),
        );
        assert_eq!(
            f.fetch(A).await.err(),
            Some(DeltaCodecError::KeyUnavailable)
        );
    }

    /// The control plane says that the tenant has a share.
    struct HasOne;

    #[async_trait::async_trait]
    impl Known for HasOne {
        async fn shares(&self, _: OrgId, _: When) -> Result<Option<Vec<[u8; 32]>>, CannotTell> {
            Ok(Some(vec![[7; 32]]))
        }
    }

    fn fetcher(known: Arc<dyn Known>, own: Option<Arc<OwnKeys>>) -> KeyserverFetcher {
        KeyserverFetcher {
            group: KeyserverClientConfig {
                addrs: Vec::new(),
                ca_path: "".into(),
                cert_path: "".into(),
                key_path: "".into(),
            },
            own,
            known,
        }
    }

    fn internal() -> TenantKeys {
        let root = InternalProvider::new(vec![5; 32]).wrap(&[6; 32], &root_aad(A));
        TenantKeys::from_parts(A, [(1, vec![5; 32])], root.unwrap(), None).unwrap()
    }

    /// Who runs a keyserver could make keys of its own choice, and would read all that is stored
    /// under them.
    #[tokio::test]
    async fn internal_keys_are_not_used_for_a_tenant_with_a_share() {
        let used = fetcher(Arc::new(HasOne), None)
            .judged(A, Ok(internal()))
            .await;
        assert_eq!(used.err(), Some(DeltaCodecError::KeyUnavailable));
        let none = crate::own_keys::known::ByTheControlPlane(None);
        let used = fetcher(Arc::new(none), None)
            .judged(A, Ok(internal()))
            .await;
        assert_eq!(used.unwrap().root(), &[6; 32]);
    }

    /// `I-K16`: what the key group has for a tenant with a key of its own are halves, and no node
    /// works with those, whether it may ask the provider or not.
    #[tokio::test]
    async fn halves_are_not_used_as_keys() {
        let halves = || crate::own_keys::tests::halves(A, 1);
        let own = crate::own_keys::tests::without_a_provider();
        let whole = own.whole(&halves()).await.unwrap();
        for own in [Some(own), None] {
            let asks = own.is_some();
            let none = crate::own_keys::known::ByTheControlPlane(None);
            let fetcher = fetcher(Arc::new(none), own);
            let used = fetcher.judged(A, Ok(halves())).await;
            let root = used.map(|used| *used.root());
            let expected = asks.then(|| *whole.root());
            assert_eq!(root, expected.ok_or(DeltaCodecError::KeyUnavailable));
        }
    }

    /// The keyservers are asked once a second while a tenant's keys cannot be used, and as before
    /// once they can: also a tenant without a key of its own, and after any kind of failure.
    #[tokio::test]
    async fn one_failure_does_not_hold_a_tenant_back_for_good() {
        let none = crate::own_keys::known::ByTheControlPlane(None);
        let own = crate::own_keys::tests::without_a_provider();
        let fetcher = fetcher(Arc::new(none), Some(Arc::clone(&own)));
        for why in [KeyManagerError::Unavailable, KeyManagerError::OwnKeyAwaited] {
            assert!(own.asks(A));
            fetcher.judged(A, Err(why)).await.unwrap_err();
            assert!(!own.asks(A));
            assert!(own.asks(B));
            fetcher.judged(A, Ok(internal())).await.unwrap();
            for _ in 0..3 {
                assert!(own.asks(A));
            }
        }
    }
}
