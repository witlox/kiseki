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
use kiseki_keymanager::KeyManagerError;

use crate::master_key::MasterKeySource;

/// The fetcher for `source`.
#[must_use]
pub fn fetcher_for(source: &MasterKeySource) -> Arc<dyn TenantKeyFetcher> {
    match source {
        MasterKeySource::Keyserver(cfg) => Arc::new(KeyserverFetcher(cfg.clone())),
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

struct KeyserverFetcher(KeyserverClientConfig);

#[async_trait::async_trait]
impl TenantKeyFetcher for KeyserverFetcher {
    async fn fetch(&self, tenant: OrgId) -> Result<TenantKeyMaterial, DeltaCodecError> {
        let keys = ensure_tenant_keys(&self.0, tenant)
            .await
            .map_err(|e| match e {
                KeyManagerError::TenantShredded => DeltaCodecError::TenantShredded,
                _ => DeltaCodecError::KeyUnavailable,
            })?;
        let root = keys.unwrap_root().map_err(|e| {
            tracing::error!(?tenant, error = %e, "tenant root does not unwrap under its KEK");
            DeltaCodecError::KeyUnavailable
        })?;
        let epochs: BTreeMap<u64, [u8; 32]> = keys.keks().map(|(e, k)| (e, *k)).collect();
        TenantKeyMaterial::new(epochs, *root)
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
        let f = fetcher_for(&MasterKeySource::Unconfigured("test".into()));
        assert_eq!(
            f.fetch(A).await.err(),
            Some(DeltaCodecError::KeyUnavailable)
        );
    }
}
