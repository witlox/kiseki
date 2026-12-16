//! Sealed delta payloads (I-K3, ADR-003 Rev 2; GH #332 phase 4).
//!
//! A delta payload (names, attributes, inline data) is sealed under
//! `DEK = HKDF(HKDF(master[e], object_id) || secret, object_id)`, with a
//! fresh 128-bit `object_id` and a fresh 32-byte `secret` from the CSPRNG
//! per seal (`I-K7`). The secret travels in the payload's own envelope,
//! wrapped under the tenant KEK with the object id as AAD. A delta
//! belongs to one tenant, so the wrapping attributes nothing new.
//!
//! Layout (all integers little-endian):
//!
//! ```text
//! magic "KSD\x02" (4) | object_id (16) | system_epoch (8)
//!   | wrapped secret (68: KEK epoch, nonce, ciphertext, tag)
//!   | ciphertext | tag (16)
//! ```
//!
//! The GCM nonce is derived with the DEK, so it is not stored. The AEAD's
//! AAD is the 28-byte prefix (magic, object id, system epoch), so neither
//! can be swapped. Bytes without the magic are refused: there is no
//! unsealed form and no migration from one.

use kiseki_common::tenancy::KeyEpoch;

use crate::aead::{Aead, GCM_TAG_LEN};
use crate::error::CryptoError;
use crate::keys::{SystemMasterKey, TenantKek};
use crate::object_key::{
    derive_object_dek_and_nonce, random_object_id, unwrap_object_secret, wrap_object_secret,
    wrapped_secret_epoch, ObjectSecret, WRAPPED_SECRET_LEN,
};

const MAGIC: [u8; 4] = *b"KSD\x02";
const PREFIX_LEN: usize = 4 + 16 + 8;
const HEADER_LEN: usize = PREFIX_LEN + WRAPPED_SECRET_LEN;

/// The clear header of a sealed delta payload: what a reader needs to
/// pick its keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealedDeltaHeader {
    /// Per-seal object id (CSPRNG).
    pub object_id: [u8; 16],
    /// System master key epoch.
    pub system_epoch: KeyEpoch,
    /// Tenant KEK epoch that wrapped the secret.
    pub tenant_epoch: KeyEpoch,
}

/// Parse the header without opening anything.
///
/// # Errors
/// The bytes are not a sealed delta payload (no magic, or too short).
pub fn parse_sealed_delta(sealed: &[u8]) -> Result<SealedDeltaHeader, CryptoError> {
    if sealed.len() < HEADER_LEN + GCM_TAG_LEN || sealed[..4] != MAGIC {
        return Err(CryptoError::InvalidEnvelope(
            "not a sealed delta payload".into(),
        ));
    }
    let mut object_id = [0u8; 16];
    object_id.copy_from_slice(&sealed[4..20]);
    let mut e = [0u8; 8];
    e.copy_from_slice(&sealed[20..28]);
    Ok(SealedDeltaHeader {
        object_id,
        system_epoch: KeyEpoch(u64::from_le_bytes(e)),
        tenant_epoch: wrapped_secret_epoch(&sealed[PREFIX_LEN..HEADER_LEN])?,
    })
}

/// Seal a delta payload for the tenant whose KEK is `kek`.
///
/// # Errors
/// CSPRNG, derivation or AEAD failure.
pub fn seal_delta_payload(
    aead: &Aead,
    master: &SystemMasterKey,
    kek: &TenantKek,
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let object_id = random_object_id()?;
    let secret = ObjectSecret::random()?;
    let wrapped = wrap_object_secret(aead, kek, &object_id, &secret)?;
    let (dek, nonce) = derive_object_dek_and_nonce(master, &object_id, &secret)?;

    let mut out = Vec::with_capacity(HEADER_LEN + plaintext.len() + GCM_TAG_LEN);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&object_id);
    out.extend_from_slice(&master.epoch.0.to_le_bytes());
    let ct = aead.seal_with_nonce(&dek, nonce, plaintext, &out[..PREFIX_LEN])?;
    out.extend_from_slice(&wrapped);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Open a sealed delta payload. The caller picks `master` and `kek` by
/// the epochs in [`parse_sealed_delta`].
///
/// # Errors
/// Not sealed, epoch mismatch, wrong key, or tampering.
pub fn open_delta_payload(
    aead: &Aead,
    master: &SystemMasterKey,
    kek: &TenantKek,
    sealed: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let header = parse_sealed_delta(sealed)?;
    if header.system_epoch != master.epoch {
        return Err(CryptoError::AuthenticationFailed);
    }
    let secret = unwrap_object_secret(
        aead,
        kek,
        &header.object_id,
        &sealed[PREFIX_LEN..HEADER_LEN],
    )?;
    let (dek, nonce) = derive_object_dek_and_nonce(master, &header.object_id, &secret)?;
    aead.open(&dek, &nonce, &sealed[HEADER_LEN..], &sealed[..PREFIX_LEN])
}
