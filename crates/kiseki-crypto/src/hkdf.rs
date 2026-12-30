//! HKDF-SHA256 system DEK derivation (ADR-003).
//!
//! ```text
//! system_dek = HKDF-SHA256(
//!     key  = system_master_key[epoch],
//!     salt = chunk_id,
//!     info = "kiseki-chunk-dek-v1"
//! )
//! ```
//!
//! Derivation is **local** on storage nodes — the key manager never
//! sees individual chunk IDs (ADV-ARCH-01 fix).

use aws_lc_rs::hkdf::{Salt, HKDF_SHA256};
use kiseki_common::ids::ChunkId;
use zeroize::Zeroizing;

use crate::error::CryptoError;
use crate::keys::SystemMasterKey;

/// HKDF info string — versioned for crypto-agility.
const HKDF_INFO: &[u8] = b"kiseki-chunk-dek-v1";

/// HKDF info string for the convergent GCM nonce (ADR-044). Distinct
/// label from `HKDF_INFO` so the nonce and DEK are domain-separated
/// even though both derive from `(master, chunk_id)`.
const HKDF_NONCE_INFO: &[u8] = b"kiseki-chunk-nonce-v1";

/// HKDF info string for the per-tenant dedup HMAC key (ADR-044).
/// Domain-separated from the chunk DEK/nonce labels.
const HKDF_TENANT_DEDUP_INFO: &[u8] = b"kiseki-tenant-dedup-hmac-v1";

/// HKDF info string for the check value of a master key (`I-K6`).
const HKDF_CHECK_INFO: &[u8] = b"kiseki-master-key-check-v1";

/// What tells two master keys of the same epoch apart and says nothing about
/// either (`I-K6`): 16 bytes that only the key itself leads to. A key group
/// that was restored from an older backup makes another key under a number that
/// was used before.
///
/// # Errors
/// The derivation failed.
pub fn master_key_check(master: &SystemMasterKey) -> Result<[u8; 16], CryptoError> {
    let prk = Salt::new(HKDF_SHA256, &master.epoch.0.to_be_bytes()).extract(master.material());
    let mut check = [0u8; 32];
    prk.expand(&[HKDF_CHECK_INFO], HkdfLen)
        .and_then(|okm| okm.fill(&mut check))
        .map_err(|_| CryptoError::HkdfFailed)?;
    let mut short = [0u8; 16];
    short.copy_from_slice(&check[..16]);
    Ok(short)
}

/// Derive a per-chunk system DEK from the master key and chunk ID.
///
/// Deterministic: same `(master_key, chunk_id)` always yields the same
/// DEK. This is the core property that eliminates per-chunk key storage.
pub fn derive_system_dek(
    master: &SystemMasterKey,
    chunk_id: &ChunkId,
) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    let salt = Salt::new(HKDF_SHA256, &chunk_id.0);
    let prk = salt.extract(master.material());

    let mut dek = Zeroizing::new([0u8; 32]);
    prk.expand(&[HKDF_INFO], HkdfLen)
        .and_then(|okm| okm.fill(&mut *dek))
        .map_err(|_| CryptoError::HkdfFailed)?;

    Ok(dek)
}

/// Derive the **convergent** GCM nonce for a chunk (ADR-044).
///
/// Deterministic in `(master, chunk_id)`, like [`derive_system_dek`], but
/// with a distinct info label. Because `chunk_id` is a content hash,
/// identical content yields the identical nonce — making AEAD sealing
/// convergent (identical content ⇒ identical ciphertext), which is the
/// property content-addressed dedup requires. GCM-safe: the DEK is
/// already unique per `chunk_id`, so each (key, nonce) pair encrypts
/// exactly one plaintext (see ADR-044 "Why this is GCM-safe").
pub fn derive_convergent_nonce(
    master: &SystemMasterKey,
    chunk_id: &ChunkId,
) -> Result<[u8; 12], CryptoError> {
    let salt = Salt::new(HKDF_SHA256, &chunk_id.0);
    let prk = salt.extract(master.material());

    let mut nonce = [0u8; 12];
    prk.expand(&[HKDF_NONCE_INFO], NonceLen)
        .and_then(|okm| okm.fill(&mut nonce))
        .map_err(|_| CryptoError::HkdfFailed)?;

    Ok(nonce)
}

/// #155 Win 1: derive both the per-chunk DEK and the convergent nonce
/// from a **single** HKDF-Extract.
///
/// `derive_system_dek` and `derive_convergent_nonce` each call
/// `Salt::new(HKDF_SHA256, chunk_id).extract(master)` with identical
/// inputs — same PRK both times. RFC 5869 §3.2 explicitly contemplates
/// multiple `expand()` calls from one `extract()`, and that's exactly
/// what we do here: one Extract, two Expands with distinct info labels.
///
/// FIPS posture: identical to the pair of single-purpose functions
/// above — same primitives (`Salt::extract`, `Prk::expand`), same
/// FIPS-validated aws-lc-rs path, same domain separation via the
/// `HKDF_INFO` / `HKDF_NONCE_INFO` labels. The output bytes are
/// bit-identical to calling the two functions in sequence.
pub fn derive_system_dek_and_nonce(
    master: &SystemMasterKey,
    chunk_id: &ChunkId,
) -> Result<(Zeroizing<[u8; 32]>, [u8; 12]), CryptoError> {
    let salt = Salt::new(HKDF_SHA256, &chunk_id.0);
    let prk = salt.extract(master.material());

    let mut dek = Zeroizing::new([0u8; 32]);
    prk.expand(&[HKDF_INFO], HkdfLen)
        .and_then(|okm| okm.fill(&mut *dek))
        .map_err(|_| CryptoError::HkdfFailed)?;

    let mut nonce = [0u8; 12];
    prk.expand(&[HKDF_NONCE_INFO], NonceLen)
        .and_then(|okm| okm.fill(&mut nonce))
        .map_err(|_| CryptoError::HkdfFailed)?;

    Ok((dek, nonce))
}

/// Derive a tenant's dedup HMAC key from the master key (ADR-044).
///
/// `chunk_id = HMAC-SHA256(tenant_dedup_key, plaintext)` under
/// `DedupPolicy::TenantIsolated`. Deriving the key from the system master
/// key (rather than `SHA-256(plaintext)`, the `CrossTenant` default) makes
/// the chunk ID a *secret* function of the content: an adversary cannot
/// compute it offline to run the confirmation-of-content oracle without
/// the master key. Salting on `tenant_id` confines dedup — and the oracle
/// — to a single tenant: two tenants storing identical content derive
/// different keys, so their `chunk_id`s differ and cannot cross-dedup.
///
/// Deterministic in `(master, tenant_id)`, so the same tenant's identical
/// content always converges to the same `chunk_id` (the property dedup +
/// convergent encryption require).
pub fn derive_tenant_dedup_key(
    master: &SystemMasterKey,
    tenant_id: &[u8],
) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    let salt = Salt::new(HKDF_SHA256, tenant_id);
    let prk = salt.extract(master.material());

    let mut key = Zeroizing::new([0u8; 32]);
    prk.expand(&[HKDF_TENANT_DEDUP_INFO], HkdfLen)
        .and_then(|okm| okm.fill(&mut *key))
        .map_err(|_| CryptoError::HkdfFailed)?;

    Ok(key)
}

/// Helper type for HKDF output length.
struct HkdfLen;

impl aws_lc_rs::hkdf::KeyType for HkdfLen {
    fn len(&self) -> usize {
        32
    }
}

/// Helper type for the 12-byte GCM nonce HKDF output.
struct NonceLen;

impl aws_lc_rs::hkdf::KeyType for NonceLen {
    fn len(&self) -> usize {
        12
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_common::tenancy::KeyEpoch;

    #[test]
    fn deterministic_derivation() {
        let master = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
        let chunk_id = ChunkId([0xab; 32]);

        let dek1 = derive_system_dek(&master, &chunk_id);
        let dek2 = derive_system_dek(&master, &chunk_id);

        assert!(dek1.is_ok());
        assert!(dek2.is_ok());
        assert_eq!(
            *dek1.unwrap_or_else(|_| unreachable!()),
            *dek2.unwrap_or_else(|_| unreachable!())
        );
    }

    #[test]
    fn different_chunk_ids_yield_different_deks() {
        let master = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
        let id_a = ChunkId([0xaa; 32]);
        let id_b = ChunkId([0xbb; 32]);

        let dek_a = derive_system_dek(&master, &id_a).unwrap_or_else(|_| unreachable!());
        let dek_b = derive_system_dek(&master, &id_b).unwrap_or_else(|_| unreachable!());

        assert_ne!(*dek_a, *dek_b);
    }

    #[test]
    fn different_master_keys_yield_different_deks() {
        let master_a = SystemMasterKey::new([0x01; 32], KeyEpoch(1));
        let master_b = SystemMasterKey::new([0x02; 32], KeyEpoch(2));
        let chunk_id = ChunkId([0xcc; 32]);

        let dek_a = derive_system_dek(&master_a, &chunk_id).unwrap_or_else(|_| unreachable!());
        let dek_b = derive_system_dek(&master_b, &chunk_id).unwrap_or_else(|_| unreachable!());

        assert_ne!(*dek_a, *dek_b);
    }

    // ADR-044 convergent nonce.

    #[test]
    fn convergent_nonce_is_deterministic() {
        let master = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
        let chunk_id = ChunkId([0xab; 32]);
        let n1 = derive_convergent_nonce(&master, &chunk_id).unwrap_or_else(|_| unreachable!());
        let n2 = derive_convergent_nonce(&master, &chunk_id).unwrap_or_else(|_| unreachable!());
        assert_eq!(n1, n2, "same (master, chunk_id) must yield the same nonce");
    }

    #[test]
    fn convergent_nonce_differs_per_chunk_id() {
        let master = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
        let na = derive_convergent_nonce(&master, &ChunkId([0xaa; 32]))
            .unwrap_or_else(|_| unreachable!());
        let nb = derive_convergent_nonce(&master, &ChunkId([0xbb; 32]))
            .unwrap_or_else(|_| unreachable!());
        assert_ne!(na, nb, "distinct chunk_ids must yield distinct nonces");
    }

    #[test]
    fn convergent_nonce_is_domain_separated_from_dek() {
        // The nonce derivation must not leak the DEK: deriving a nonce
        // and a DEK from the same (master, chunk_id) uses distinct info
        // labels, so the 12-byte nonce must not be a prefix of the DEK.
        let master = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
        let chunk_id = ChunkId([0xcd; 32]);
        let nonce = derive_convergent_nonce(&master, &chunk_id).unwrap_or_else(|_| unreachable!());
        let dek = derive_system_dek(&master, &chunk_id).unwrap_or_else(|_| unreachable!());
        assert_ne!(
            &nonce[..],
            &dek[..12],
            "nonce must be domain-separated from the DEK"
        );
    }

    // #155 Win 1: combined derivation.

    #[test]
    fn combined_dek_and_nonce_matches_pair() {
        // The combined `derive_system_dek_and_nonce` MUST produce
        // bit-identical output to the pair of single-purpose calls.
        // This is the FIPS-equivalence claim: same primitives + same
        // domain separation = same bytes.
        let master = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
        for chunk_byte in [0x00u8, 0xab, 0xff] {
            let chunk_id = ChunkId([chunk_byte; 32]);
            let dek_solo = derive_system_dek(&master, &chunk_id).unwrap_or_else(|_| unreachable!());
            let nonce_solo =
                derive_convergent_nonce(&master, &chunk_id).unwrap_or_else(|_| unreachable!());
            let (dek_combo, nonce_combo) =
                derive_system_dek_and_nonce(&master, &chunk_id).unwrap_or_else(|_| unreachable!());
            assert_eq!(*dek_solo, *dek_combo, "DEK must match pair output");
            assert_eq!(nonce_solo, nonce_combo, "nonce must match pair output");
        }
    }

    // ADR-044 tenant dedup HMAC key.

    #[test]
    fn tenant_dedup_key_is_deterministic() {
        let master = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
        let tenant = [0x01u8; 16];
        let k1 = derive_tenant_dedup_key(&master, &tenant).unwrap_or_else(|_| unreachable!());
        let k2 = derive_tenant_dedup_key(&master, &tenant).unwrap_or_else(|_| unreachable!());
        assert_eq!(*k1, *k2, "same (master, tenant) must yield the same key");
    }

    #[test]
    fn tenant_dedup_key_differs_per_tenant() {
        let master = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
        let ka = derive_tenant_dedup_key(&master, &[0x01u8; 16]).unwrap_or_else(|_| unreachable!());
        let kb = derive_tenant_dedup_key(&master, &[0x02u8; 16]).unwrap_or_else(|_| unreachable!());
        assert_ne!(
            *ka, *kb,
            "distinct tenants must derive distinct dedup keys (no cross-tenant dedup)"
        );
    }

    #[test]
    fn tenant_dedup_key_is_domain_separated_from_dek() {
        // Reusing tenant bytes as a chunk_id salt must not collide the
        // dedup key with a chunk DEK — distinct info labels guarantee it.
        let master = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
        let bytes = [0x07u8; 32];
        let dedup = derive_tenant_dedup_key(&master, &bytes).unwrap_or_else(|_| unreachable!());
        let dek = derive_system_dek(&master, &ChunkId(bytes)).unwrap_or_else(|_| unreachable!());
        assert_ne!(
            *dedup, *dek,
            "tenant dedup key must be domain-separated from the chunk DEK"
        );
    }

    /// `I-K6`: a check says which key it is, and of which epoch.
    #[test]
    fn a_check_tells_keys_and_epochs_apart() {
        use kiseki_common::tenancy::KeyEpoch;
        let of = |m: u8, e| master_key_check(&SystemMasterKey::new([m; 32], KeyEpoch(e))).unwrap();
        assert_eq!(of(1, 2), of(1, 2));
        assert_ne!(of(1, 2), of(3, 2));
        assert_ne!(of(1, 2), of(1, 3));
    }
}
