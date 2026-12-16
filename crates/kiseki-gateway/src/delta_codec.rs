//! The Rev 2 delta payload codec (I-K3, ADR-003 Rev 2; GH #332 phase 4).
//!
//! Implements `kiseki_composition::sealing::DeltaPayloadCodec` over
//! `kiseki_crypto::delta_payload`. Seals under the current master key and
//! the tenant's current KEK; opens with the keys named by the epochs in
//! the sealed header, so payloads sealed before a rotation still open.
//! Where keys come from (master key store, tenant key cache under I-K15)
//! is the [`DeltaKeySource`]'s business: phase 5 wires it.

use std::sync::Arc;

use kiseki_common::ids::OrgId;
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::sealing::{DeltaCodecError, DeltaPayloadCodec};
use kiseki_crypto::aead::Aead;
use kiseki_crypto::delta_payload::{open_delta_payload, parse_sealed_delta, seal_delta_payload};
use kiseki_crypto::keys::{SystemMasterKey, TenantKek};

/// Where the codec gets keys. `None` means the current epoch.
#[async_trait::async_trait]
pub trait DeltaKeySource: Send + Sync {
    /// The system master key at `epoch`.
    async fn master_key(&self, epoch: Option<KeyEpoch>)
        -> Result<SystemMasterKey, DeltaCodecError>;
    /// `tenant`'s KEK at `epoch`. `TenantShredded` once crypto-shredded.
    async fn tenant_kek(
        &self,
        tenant: OrgId,
        epoch: Option<KeyEpoch>,
    ) -> Result<TenantKek, DeltaCodecError>;
}

/// ADR-003 Rev 2 sealing of delta payloads.
pub struct Rev2DeltaCodec {
    aead: Aead,
    keys: Arc<dyn DeltaKeySource>,
}

impl Rev2DeltaCodec {
    /// A codec drawing keys from `keys`.
    #[must_use]
    pub fn new(keys: Arc<dyn DeltaKeySource>) -> Self {
        Self {
            aead: Aead::new(),
            keys,
        }
    }
}

#[async_trait::async_trait]
impl DeltaPayloadCodec for Rev2DeltaCodec {
    async fn seal(&self, tenant: OrgId, plaintext: &[u8]) -> Result<Vec<u8>, DeltaCodecError> {
        // The tenant key first: a shredded tenant reports as shredded
        // even when the master key is also missing.
        let kek = self.keys.tenant_kek(tenant, None).await?;
        let master = self.keys.master_key(None).await?;
        seal_delta_payload(&self.aead, &master, &kek, plaintext)
            .map_err(|_| DeltaCodecError::KeyUnavailable)
    }

    async fn open(&self, tenant: OrgId, sealed: &[u8]) -> Result<Vec<u8>, DeltaCodecError> {
        let header = parse_sealed_delta(sealed).map_err(|_| DeltaCodecError::NotSealed)?;
        let kek = self
            .keys
            .tenant_kek(tenant, Some(header.tenant_epoch))
            .await?;
        let master = self.keys.master_key(Some(header.system_epoch)).await?;
        open_delta_payload(&self.aead, &master, &kek, sealed)
            .map_err(|_| DeltaCodecError::Undecryptable)
    }
}
