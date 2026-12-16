#![allow(clippy::unwrap_used, clippy::expect_used)]
//! GH #332 phase 4: the Rev 2 delta payload codec picks keys by the
//! epochs in the sealed header, so payloads sealed before a master-key or
//! tenant-KEK rotation still open, and it reports the key source's
//! unavailable / shredded verdicts unchanged.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use kiseki_common::ids::OrgId;
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::sealing::{DeltaCodecError, DeltaPayloadCodec};
use kiseki_crypto::keys::{SystemMasterKey, TenantKek};
use kiseki_gateway::delta_codec::{DeltaKeySource, Rev2DeltaCodec};

const T: OrgId = OrgId(uuid::Uuid::from_u128(7));

/// Key source with explicit current epochs, so a test can rotate.
struct Keys {
    master_current: Mutex<u64>,
    kek_current: Mutex<u64>,
    shredded: Mutex<bool>,
    unavailable: Mutex<bool>,
    masters: HashMap<u64, [u8; 32]>,
    keks: HashMap<u64, [u8; 32]>,
}

impl Keys {
    fn new() -> Self {
        Self {
            master_current: Mutex::new(1),
            kek_current: Mutex::new(1),
            shredded: Mutex::new(false),
            unavailable: Mutex::new(false),
            masters: HashMap::from([(1, [1; 32]), (2, [2; 32])]),
            keks: HashMap::from([(1, [11; 32]), (2, [12; 32])]),
        }
    }

    fn gate(&self) -> Result<(), DeltaCodecError> {
        if *self.shredded.lock().unwrap() {
            return Err(DeltaCodecError::TenantShredded);
        }
        if *self.unavailable.lock().unwrap() {
            return Err(DeltaCodecError::KeyUnavailable);
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl DeltaKeySource for Keys {
    async fn master_key(
        &self,
        epoch: Option<KeyEpoch>,
    ) -> Result<SystemMasterKey, DeltaCodecError> {
        let e = epoch.map_or(*self.master_current.lock().unwrap(), |e| e.0);
        let m = self
            .masters
            .get(&e)
            .ok_or(DeltaCodecError::KeyUnavailable)?;
        Ok(SystemMasterKey::new(*m, KeyEpoch(e)))
    }

    async fn tenant_kek(
        &self,
        tenant: OrgId,
        epoch: Option<KeyEpoch>,
    ) -> Result<TenantKek, DeltaCodecError> {
        assert_eq!(tenant, T);
        self.gate()?;
        let e = epoch.map_or(*self.kek_current.lock().unwrap(), |e| e.0);
        let k = self.keks.get(&e).ok_or(DeltaCodecError::KeyUnavailable)?;
        Ok(TenantKek::new(*k, KeyEpoch(e)))
    }
}

fn codec() -> (Arc<Keys>, Rev2DeltaCodec) {
    let keys = Arc::new(Keys::new());
    let codec = Rev2DeltaCodec::new(Arc::clone(&keys) as Arc<dyn DeltaKeySource>);
    (keys, codec)
}

#[tokio::test]
async fn payloads_sealed_before_a_rotation_still_open() {
    let (keys, codec) = codec();
    let old = codec.seal(T, b"before").await.unwrap();
    *keys.master_current.lock().unwrap() = 2;
    *keys.kek_current.lock().unwrap() = 2;
    let new = codec.seal(T, b"after").await.unwrap();
    assert_eq!(codec.open(T, &old).await.unwrap(), b"before");
    assert_eq!(codec.open(T, &new).await.unwrap(), b"after");
}

#[tokio::test]
async fn verdicts_are_reported_unchanged() {
    let (keys, codec) = codec();
    let sealed = codec.seal(T, b"x").await.unwrap();
    assert_eq!(
        codec.open(T, b"plaintext").await,
        Err(DeltaCodecError::NotSealed)
    );

    *keys.unavailable.lock().unwrap() = true;
    assert_eq!(
        codec.open(T, &sealed).await,
        Err(DeltaCodecError::KeyUnavailable)
    );
    assert_eq!(
        codec.seal(T, b"x").await,
        Err(DeltaCodecError::KeyUnavailable)
    );

    *keys.shredded.lock().unwrap() = true;
    assert_eq!(
        codec.open(T, &sealed).await,
        Err(DeltaCodecError::TenantShredded)
    );
    assert_eq!(
        codec.seal(T, b"x").await,
        Err(DeltaCodecError::TenantShredded)
    );
}

#[tokio::test]
async fn a_tampered_payload_is_undecryptable() {
    let (_keys, codec) = codec();
    let mut sealed = codec.seal(T, b"x").await.unwrap();
    let last = sealed.len() - 1;
    sealed[last] ^= 1;
    assert_eq!(
        codec.open(T, &sealed).await,
        Err(DeltaCodecError::Undecryptable)
    );
}
