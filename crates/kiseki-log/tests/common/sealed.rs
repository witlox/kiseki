//! A payload as the log accepts it from another node: sealed (I-L7).

use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::aead::Aead;
use kiseki_crypto::delta_payload::seal_delta_payload;
use kiseki_crypto::keys::{SystemMasterKey, TenantKek};

pub fn sealed(plaintext: &[u8]) -> Vec<u8> {
    seal_delta_payload(
        &Aead::new(),
        &SystemMasterKey::new([0x11; 32], KeyEpoch(1)),
        &TenantKek::new([0x22; 32], KeyEpoch(1)),
        plaintext,
    )
    .expect("seal")
}
