//! Chunk ID derivation (I-K10, I-X2).
//!
//! - `CrossTenant`: `H(plaintext)` where `H` is selected by
//!   [`chunk_hash_algorithm()`] (BLAKE3 by default; SHA-256 when
//!   `KISEKI_CHUNK_HASH=sha256` is set). Cross-tenant dedup enabled.
//! - `TenantIsolated`: a keyed hash over `plaintext` with the
//!   tenant-specific 32-byte key — no cross-tenant dedup, zero
//!   co-occurrence leak.
//!
//! ## Algorithm choice
//!
//! ADR-044 rev-2 (2026-06-03) sets BLAKE3 as the default content-
//! addressed dedup hash. The single-thread cost of SHA-256 was 21 %
//! of single-thread 4 KiB PUT time on the in-process-persistent
//! flamegraph (2026-06-03 dev box); BLAKE3 with its AVX2 + SSE4.1
//! vectorised single-stream path drops this to roughly 4 % on the
//! same hardware. Both produce 32-byte outputs, so [`ChunkId`]'s
//! `[u8; 32]` shape is unchanged.
//!
//! **Pre-prod schema churn note** (memory `feedback_no_backcompat`):
//! a cluster that wrote chunks under SHA-256 cannot dedupe them
//! against new BLAKE3-keyed writes, and vice versa. The fix at
//! cutover is wipe-and-redeploy; production deployments stay on
//! whichever algorithm they were initialised with via the env var.
//!
//! ## FIPS deployments
//!
//! BLAKE3 is not on the FIPS 140-2/3 approved primitive list. Set
//! `KISEKI_CHUNK_HASH=sha256` at process start to force SHA-256 +
//! HMAC-SHA256. The selection is read once at first call and cached
//! in a [`std::sync::OnceLock`] — the hot path becomes a single
//! atomic load.

use std::sync::OnceLock;

use aws_lc_rs::digest;
use aws_lc_rs::hmac;
use kiseki_common::ids::ChunkId;
use kiseki_common::tenancy::DedupPolicy;

use crate::error::CryptoError;

/// Selected hash algorithm for `derive_chunk_id`. See module-level
/// docs.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ChunkHash {
    /// BLAKE3 (default). `CrossTenant`: `blake3::hash(plaintext)`.
    /// `TenantIsolated`: `blake3::keyed_hash(tenant_key_32, plaintext)`.
    Blake3,
    /// SHA-256 + HMAC-SHA256 (FIPS-friendly). `CrossTenant`:
    /// `sha256(plaintext)`. `TenantIsolated`:
    /// `HMAC-SHA256(tenant_key, plaintext)`.
    Sha256,
}

static SELECTED_HASH: OnceLock<ChunkHash> = OnceLock::new();

/// Resolve the configured chunk-hash algorithm. Reads the
/// `KISEKI_CHUNK_HASH` env var on first call and caches the
/// result. Subsequent calls are a single atomic load.
///
/// Recognised values (case-insensitive):
/// - `blake3`
/// - `sha256` / `sha-256` / `sha_256`
///
/// Unset, empty or anything else is the default: `blake3`, and `sha256` in a
/// build with the feature `fips`, which does not start with `blake3`
/// ([`crate::approved::module`]).
#[must_use]
pub fn chunk_hash_algorithm() -> ChunkHash {
    *SELECTED_HASH.get_or_init(|| {
        let raw = std::env::var("KISEKI_CHUNK_HASH").unwrap_or_default();
        hash_named(&raw, crate::approved::FIPS)
    })
}

impl ChunkHash {
    /// As `KISEKI_CHUNK_HASH` has it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Blake3 => "blake3",
            Self::Sha256 => "sha256",
        }
    }
}

/// What `KISEKI_CHUNK_HASH=<raw>` means, in a build with `fips` or without.
fn hash_named(raw: &str, fips: bool) -> ChunkHash {
    let default = if fips {
        ChunkHash::Sha256
    } else {
        ChunkHash::Blake3
    };
    let normalised = raw.trim().to_ascii_lowercase();
    match normalised.as_str() {
        "sha256" | "sha-256" | "sha_256" => ChunkHash::Sha256,
        "blake3" => ChunkHash::Blake3,
        "" => default,
        other => {
            tracing::warn!(
                value = other,
                ?default,
                "KISEKI_CHUNK_HASH: unrecognised value, taking the default",
            );
            default
        }
    }
}

/// Derive a 32-byte tenant key for BLAKE3 keyed-hash from any-length
/// HMAC key material. BLAKE3's `keyed_hash` requires exactly 32
/// bytes; the tenant HMAC key shape (per `kiseki-keymanager`) is
/// variable-length. Use BLAKE3's built-in KDF mode with a stable
/// context string so the derivation is deterministic AND domain-
/// separated from any other use of the tenant key.
fn derive_blake3_tenant_key(tenant_hmac_key: &[u8]) -> [u8; 32] {
    const CONTEXT: &str = "kiseki 2026-06-03 tenant chunk-id v1";
    blake3::derive_key(CONTEXT, tenant_hmac_key)
}

/// What tells whether bytes arrived as they were sent (SHA-256).
#[must_use]
pub fn digest_of(bytes: &[u8]) -> [u8; 32] {
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, bytes);
    let mut out = [0; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

/// Derive a chunk ID from plaintext according to the tenant's dedup
/// policy and the cluster-selected chunk-hash algorithm.
///
/// For `CrossTenant`: `ChunkId = H(plaintext)`.
/// For `TenantIsolated`: `ChunkId = keyed_H(tenant_key, plaintext)`.
///
/// `H` is BLAKE3 by default, SHA-256 when `KISEKI_CHUNK_HASH=sha256`.
///
/// The `tenant_hmac_key` must be provided when `policy` is
/// `TenantIsolated`; it is ignored for `CrossTenant`.
pub fn derive_chunk_id(
    plaintext: &[u8],
    policy: DedupPolicy,
    tenant_hmac_key: Option<&[u8]>,
) -> Result<ChunkId, CryptoError> {
    let policy_code = match policy {
        DedupPolicy::CrossTenant => crate::key_epoch_dedup_kernel::DEDUP_CROSS_TENANT,
        DedupPolicy::TenantIsolated => crate::key_epoch_dedup_kernel::DEDUP_TENANT_ISOLATED,
    };
    if !crate::key_epoch_dedup_kernel::dedup_mode_admissible(policy_code, tenant_hmac_key.is_some())
    {
        return Err(CryptoError::InvalidEnvelope(
            "tenant HMAC key required for TenantIsolated dedup".into(),
        ));
    }
    // The ID form is the verified kernel's decision (I-K10, Phase 25).
    let keyed = crate::key_epoch_dedup_kernel::chunk_id_keyed(policy_code);
    match (chunk_hash_algorithm(), keyed) {
        (ChunkHash::Blake3, false) => {
            let hash = blake3::hash(plaintext);
            Ok(ChunkId(*hash.as_bytes()))
        }
        (ChunkHash::Blake3, true) => {
            let key_bytes = tenant_hmac_key.ok_or_else(|| {
                CryptoError::InvalidEnvelope(
                    "tenant HMAC key required for TenantIsolated dedup".into(),
                )
            })?;
            let derived = derive_blake3_tenant_key(key_bytes);
            let hash = blake3::keyed_hash(&derived, plaintext);
            Ok(ChunkId(*hash.as_bytes()))
        }
        (ChunkHash::Sha256, false) => {
            let hash = digest::digest(&digest::SHA256, plaintext);
            let mut id = [0u8; 32];
            id.copy_from_slice(hash.as_ref());
            Ok(ChunkId(id))
        }
        (ChunkHash::Sha256, true) => {
            let key_bytes = tenant_hmac_key.ok_or_else(|| {
                CryptoError::InvalidEnvelope(
                    "tenant HMAC key required for TenantIsolated dedup".into(),
                )
            })?;
            let key = hmac::Key::new(hmac::HMAC_SHA256, key_bytes);
            let tag = hmac::sign(&key, plaintext);
            let mut id = [0u8; 32];
            id.copy_from_slice(tag.as_ref());
            Ok(ChunkId(id))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cross_tenant_deterministic() {
        let data = b"hello world";
        let id1 = derive_chunk_id(data, DedupPolicy::CrossTenant, None);
        let id2 = derive_chunk_id(data, DedupPolicy::CrossTenant, None);
        assert!(id1.is_ok());
        assert_eq!(
            id1.unwrap_or_else(|_| unreachable!()),
            id2.unwrap_or_else(|_| unreachable!())
        );
    }

    #[test]
    fn cross_tenant_same_data_same_id() {
        let data = b"dedup me";
        let id1 = derive_chunk_id(data, DedupPolicy::CrossTenant, None);
        let id2 = derive_chunk_id(data, DedupPolicy::CrossTenant, None);
        assert_eq!(
            id1.unwrap_or_else(|_| unreachable!()),
            id2.unwrap_or_else(|_| unreachable!())
        );
    }

    #[test]
    fn tenant_isolated_different_keys_different_ids() {
        let data = b"same data";
        let key_a = b"tenant-a-hmac-key";
        let key_b = b"tenant-b-hmac-key";
        let id_a = derive_chunk_id(data, DedupPolicy::TenantIsolated, Some(key_a));
        let id_b = derive_chunk_id(data, DedupPolicy::TenantIsolated, Some(key_b));
        assert_ne!(
            id_a.unwrap_or_else(|_| unreachable!()),
            id_b.unwrap_or_else(|_| unreachable!())
        );
    }

    #[test]
    fn tenant_isolated_requires_key() {
        let data = b"test";
        let result = derive_chunk_id(data, DedupPolicy::TenantIsolated, None);
        assert!(result.is_err());
    }

    #[test]
    fn different_data_different_ids() {
        let id1 = derive_chunk_id(b"aaa", DedupPolicy::CrossTenant, None);
        let id2 = derive_chunk_id(b"bbb", DedupPolicy::CrossTenant, None);
        assert_ne!(
            id1.unwrap_or_else(|_| unreachable!()),
            id2.unwrap_or_else(|_| unreachable!())
        );
    }

    // ---------------------------------------------------------------
    // Scenario: Write a chunk with a tenant-isolated ID (opted-out
    // tenant). Same plaintext from two tenants with different keys
    // produces different IDs (I-K10). Cross-tenant dedup cannot match.
    // ---------------------------------------------------------------
    #[test]
    fn keyed_chunk_id_unique_per_tenant_no_cross_dedup() {
        let plaintext = b"identical payload";
        let key_defense = b"org-defense-tenant-key-material!";
        let key_pharma = b"org-pharma-tenant-key-material!!";

        let id_defense =
            derive_chunk_id(plaintext, DedupPolicy::TenantIsolated, Some(key_defense)).unwrap();
        let id_pharma =
            derive_chunk_id(plaintext, DedupPolicy::TenantIsolated, Some(key_pharma)).unwrap();

        assert_ne!(
            id_defense, id_pharma,
            "tenant-keyed IDs must differ across tenants (cross-tenant dedup blocked)"
        );

        let id_defense_2 =
            derive_chunk_id(plaintext, DedupPolicy::TenantIsolated, Some(key_defense)).unwrap();
        assert_eq!(
            id_defense, id_defense_2,
            "tenant-keyed ID must be deterministic within a tenant"
        );

        let id_cross = derive_chunk_id(plaintext, DedupPolicy::CrossTenant, None).unwrap();
        assert_ne!(
            id_cross, id_defense,
            "tenant-keyed ID must differ from cross-tenant ID"
        );
    }

    /// I-K10 (Phase 25): the ID form is the verified kernel's decision,
    /// keyed exactly for `TenantIsolated` (code 1).
    #[test]
    fn chunk_id_form_is_the_kernel_decision() {
        use crate::key_epoch_dedup_kernel::{
            chunk_id_keyed, DEDUP_CROSS_TENANT, DEDUP_TENANT_ISOLATED,
        };
        assert!(!chunk_id_keyed(DEDUP_CROSS_TENANT));
        assert!(chunk_id_keyed(DEDUP_TENANT_ISOLATED));
        assert!(!chunk_id_keyed(2));
    }

    #[test]
    fn a_fips_build_names_chunks_with_sha256_unless_told_otherwise() {
        for (raw, normal, fips) in [
            ("", ChunkHash::Blake3, ChunkHash::Sha256),
            ("a typo", ChunkHash::Blake3, ChunkHash::Sha256),
            (" SHA-256 ", ChunkHash::Sha256, ChunkHash::Sha256),
            ("blake3", ChunkHash::Blake3, ChunkHash::Blake3),
        ] {
            assert_eq!(hash_named(raw, false), normal, "{raw:?}");
            assert_eq!(hash_named(raw, true), fips, "{raw:?}");
        }
        if std::env::var("KISEKI_CHUNK_HASH").is_err() {
            let this = hash_named("", crate::approved::FIPS);
            assert_eq!(chunk_hash_algorithm(), this);
        }
    }
}
