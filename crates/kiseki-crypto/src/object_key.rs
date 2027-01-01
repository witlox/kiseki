//! ADR-003 Rev 2 key derivation and ADR-044 rev 3's tenant root (GH #332).
//!
//! The DEK has two secret inputs, one per layer of ADR-002:
//!
//! ```text
//! sys_key    = HKDF-SHA256(ikm = system_master_key[epoch], salt = object_id,
//!                          info = "kiseki-object-sys-v2")
//! system_dek = HKDF-SHA256(ikm = sys_key || object_secret, salt = object_id,
//!                          info = "kiseki-object-dek-v2")
//! ```
//!
//! The GCM nonce comes from the second stage too, under its own label, so
//! sealing stays convergent (ADR-044): one tenant's identical content
//! gives one secret, one DEK, one nonce, one ciphertext.
//!
//! **The object secret.** For a chunk, a keyed hash of its plaintext
//! under a scope key: derived from the tenant root (per-tenant dedup, the
//! default) or from 32 zero bytes (opt-in cross-tenant dedup). For a
//! delta payload, 32 CSPRNG bytes. Outside a component acting for a
//! referencing tenant it exists only wrapped under the tenant KEK, with
//! the object id as AAD (ADR-003 Rev 2; the wrap is the KMS provider's,
//! ADR-028).
//!
//! **Hash profile** (ADR-044): BLAKE3 by default (`keyed_hash`, with
//! `derive_key` as the KDF); FIPS deployments use HMAC-SHA256 with
//! HKDF-SHA256 as the KDF. Either way a scope key is a full 32-byte KDF
//! output, never a literal string.

use aws_lc_rs::hkdf::{Salt, HKDF_SHA256};
use aws_lc_rs::hmac;
use kiseki_common::ids::ChunkId;
use zeroize::Zeroizing;

use crate::aead::{Aead, GCM_NONCE_LEN, GCM_TAG_LEN};
use crate::envelope::Envelope;
use crate::error::CryptoError;
use crate::keys::SystemMasterKey;

const SYS_INFO: &[u8] = b"kiseki-object-sys-v2";
const DEK_INFO: &[u8] = b"kiseki-object-dek-v2";
const NONCE_INFO: &[u8] = b"kiseki-object-nonce-v2";
/// ADR-003 Rev 2's chunk-secret scope label.
const CHUNK_SECRET_LABEL: &str = "kiseki 2026-12-15 chunk-secret v1";
/// ADR-044 rev 3: the dedup key, under its own label.
const TENANT_DEDUP_LABEL: &[u8] = b"kiseki 2026-12-16 tenant-dedup v1";

/// A tenant's root secret (ADR-044 rev 3). Tenant key material
/// (`I-K15`): held only under the crypto-shred cache TTL. Locked in memory
/// and dump-excluded where it lives, like the cache it is copied from
/// (`I-O3` as amended by D26c).
pub struct TenantRoot(crate::keys::LockedSecret32);

impl TenantRoot {
    /// Wrap 32 root bytes (unwrapped from the tenant key store).
    #[must_use]
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(crate::keys::LockedSecret32::new(bytes))
    }

    /// Whether the copy is locked in memory.
    #[must_use]
    pub fn mlocked(&self) -> bool {
        self.0.mlocked()
    }
}

/// The per-object secret input to the DEK (ADR-003 Rev 2). Tenant key
/// material (`I-K15`).
pub struct ObjectSecret(Zeroizing<[u8; 32]>);

impl ObjectSecret {
    /// Wrap 32 secret bytes (computed, or unwrapped under the tenant KEK).
    #[must_use]
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// A fresh secret from the CSPRNG: a delta payload's (`I-K7`).
    ///
    /// # Errors
    /// The CSPRNG failed.
    pub fn random() -> Result<Self, CryptoError> {
        let mut s = Zeroizing::new([0u8; 32]);
        aws_lc_rs::rand::fill(&mut *s).map_err(|_| CryptoError::HkdfFailed)?;
        Ok(Self(s))
    }

    /// The secret bytes, for wrapping under the tenant KEK.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Debug for ObjectSecret {
    // I-K8: never print key material.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ObjectSecret(..)")
    }
}

/// A delta payload's object id: 128 bits from the CSPRNG, carried in its
/// envelope header (ADR-003 Rev 2; not a sequence number, not a shard).
///
/// # Errors
/// The CSPRNG failed.
pub fn random_object_id() -> Result<[u8; 16], CryptoError> {
    let mut id = [0u8; 16];
    aws_lc_rs::rand::fill(&mut id).map_err(|_| CryptoError::HkdfFailed)?;
    Ok(id)
}

/// Which hash profile derives chunk secrets (ADR-044).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashProfile {
    /// BLAKE3 `keyed_hash` / `derive_key` (default).
    Blake3,
    /// HMAC-SHA256 / HKDF-SHA256 (FIPS deployments).
    Fips,
}

impl HashProfile {
    /// The cluster's profile: follows `KISEKI_CHUNK_HASH`, like chunk ids.
    #[must_use]
    pub fn selected() -> Self {
        match crate::chunk_id::chunk_hash_algorithm() {
            crate::chunk_id::ChunkHash::Blake3 => Self::Blake3,
            crate::chunk_id::ChunkHash::Sha256 => Self::Fips,
        }
    }
}

/// Whose content a chunk secret converges over.
#[derive(Clone, Copy)]
pub enum ChunkScope<'a> {
    /// One tenant (the default, `I-K10`).
    Tenant(&'a TenantRoot),
    /// Every tenant that opted in to cross-tenant dedup.
    CrossTenant,
}

pub(crate) fn hkdf32(
    ikm: &[u8],
    salt: &[u8],
    info: &[u8],
) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    let prk = Salt::new(HKDF_SHA256, salt).extract(ikm);
    let mut out = Zeroizing::new([0u8; 32]);
    prk.expand(&[info], Len32)
        .and_then(|okm| okm.fill(&mut *out))
        .map_err(|_| CryptoError::HkdfFailed)?;
    Ok(out)
}

/// The chunk-secret scope key for `scope`.
#[must_use]
pub fn chunk_scope_key(profile: HashProfile, scope: ChunkScope<'_>) -> Zeroizing<[u8; 32]> {
    let zero = [0u8; 32];
    let material: &[u8; 32] = match scope {
        ChunkScope::Tenant(root) => root.0.as_bytes(),
        ChunkScope::CrossTenant => &zero,
    };
    match profile {
        HashProfile::Blake3 => Zeroizing::new(blake3::derive_key(CHUNK_SECRET_LABEL, material)),
        // HKDF over a 32-byte input with a fixed label cannot fail.
        HashProfile::Fips => hkdf32(material, &[], CHUNK_SECRET_LABEL.as_bytes())
            .unwrap_or_else(|_| Zeroizing::new([0u8; 32])),
    }
}

/// A chunk's secret: `keyed_H(scope_key, plaintext)`.
#[must_use]
pub fn chunk_secret_with(
    profile: HashProfile,
    scope_key: &[u8; 32],
    plaintext: &[u8],
) -> ObjectSecret {
    match profile {
        HashProfile::Blake3 => {
            ObjectSecret::from_bytes(*blake3::keyed_hash(scope_key, plaintext).as_bytes())
        }
        HashProfile::Fips => {
            let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, scope_key), plaintext);
            let mut s = [0u8; 32];
            s.copy_from_slice(tag.as_ref());
            ObjectSecret::from_bytes(s)
        }
    }
}

/// [`chunk_secret_with`] under the cluster's hash profile.
#[must_use]
pub fn chunk_secret(scope_key: &[u8; 32], plaintext: &[u8]) -> ObjectSecret {
    chunk_secret_with(HashProfile::selected(), scope_key, plaintext)
}

/// The tenant's dedup key (ADR-044 rev 3, #110): from the tenant root,
/// not the master key, so it is stable across master-key and KEK rotation
/// and Kiseki cannot compute it without acting for the tenant.
#[must_use]
pub fn tenant_dedup_key(root: &TenantRoot) -> Zeroizing<[u8; 32]> {
    // HKDF over a 32-byte input with a fixed label cannot fail.
    hkdf32(root.0.as_bytes(), &[], TENANT_DEDUP_LABEL).unwrap_or_else(|_| Zeroizing::new([0u8; 32]))
}

/// AAD label for an object secret wrapped under a tenant KEK.
const WRAP_AAD_LABEL: &[u8] = b"kiseki 2026-12-16 object-secret wrap v1/";
/// Wrapped layout: KEK epoch (8, LE) ‖ nonce (12) ‖ ciphertext (32) ‖ tag (16).
/// Length of a wrapped object secret.
pub const WRAPPED_SECRET_LEN: usize = 8 + GCM_NONCE_LEN + 32 + GCM_TAG_LEN;
const WRAPPED_LEN: usize = WRAPPED_SECRET_LEN;

/// AAD label for the secret of a compressed chunk (ADR-044 C3).
const PACKED_AAD_LABEL: &[u8] = b"kiseki 2026-12-30 compressed-chunk secret wrap v1/";
/// Behind the wrapped secret of a compressed chunk: how long it is stored (4, LE).
const PACKED_TAIL: usize = 4;
/// The label under which the keys for compressed chunks come from the tenant's (ADR-044 C2).
const PACKED_KEY_LABEL: &[u8] = b"kiseki-compressed-chunk-v1";

/// The key that compressed chunks get in the place of `key`, for their ids or their secrets.
/// So no other chunk has the id of a compressed one, whatever is in it.
///
/// # Errors
/// HKDF failed.
pub fn packed_key(key: &[u8; 32]) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    hkdf32(key, &[], PACKED_KEY_LABEL)
}

/// How long the stored chunk is, if the reference with this wrapped secret says that it is
/// compressed. Only what [`unwrap_object_secret`] has opened is sure to be true.
#[must_use]
pub fn packed_len(wrapped: &[u8]) -> Option<u32> {
    let tail = wrapped.get(WRAPPED_LEN..)?;
    Some(u32::from_le_bytes(tail.try_into().ok()?))
}

fn wrap_aad(object_id: &[u8], packed: Option<u32>) -> Vec<u8> {
    let mut aad = Vec::with_capacity(PACKED_AAD_LABEL.len() + PACKED_TAIL + object_id.len());
    if let Some(len) = packed {
        aad.extend_from_slice(PACKED_AAD_LABEL);
        aad.extend_from_slice(&len.to_le_bytes());
    } else {
        aad.extend_from_slice(WRAP_AAD_LABEL);
    }
    aad.extend_from_slice(object_id);
    aad
}

/// Wrap an object secret under the tenant KEK, bound to `object_id` by
/// AAD (ADR-003 Rev 2). The only form in which the secret is stored or
/// sent. The blob names the KEK epoch that opens it.
///
/// # Errors
/// The AEAD or the CSPRNG failed.
pub fn wrap_object_secret(
    aead: &Aead,
    kek: &crate::keys::TenantKek,
    object_id: &[u8],
    secret: &ObjectSecret,
) -> Result<Vec<u8>, CryptoError> {
    wrap(aead, kek, object_id, secret, None)
}

/// [`wrap_object_secret`] for a compressed chunk that is stored in `len` bytes (ADR-044 C3).
///
/// # Errors
/// The AEAD or the CSPRNG failed.
pub fn wrap_packed_secret(
    aead: &Aead,
    kek: &crate::keys::TenantKek,
    object_id: &[u8],
    secret: &ObjectSecret,
    len: u32,
) -> Result<Vec<u8>, CryptoError> {
    wrap(aead, kek, object_id, secret, Some(len))
}

fn wrap(
    aead: &Aead,
    kek: &crate::keys::TenantKek,
    object_id: &[u8],
    secret: &ObjectSecret,
    packed: Option<u32>,
) -> Result<Vec<u8>, CryptoError> {
    // I-O3: the KEK where it is locked, not an unlocked stack copy.
    let key = kek.locked_key();
    let (ct, nonce) = aead.seal(key, &*secret.0, &wrap_aad(object_id, packed))?;
    let mut out = Vec::with_capacity(WRAPPED_LEN + PACKED_TAIL);
    out.extend_from_slice(&kek.epoch.0.to_le_bytes());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    if let Some(len) = packed {
        out.extend_from_slice(&len.to_le_bytes());
    }
    Ok(out)
}

/// The tenant KEK epoch a wrapped secret needs.
///
/// # Errors
/// The blob is not a wrapped object secret.
pub fn wrapped_secret_epoch(
    wrapped: &[u8],
) -> Result<kiseki_common::tenancy::KeyEpoch, CryptoError> {
    if ![WRAPPED_LEN, WRAPPED_LEN + PACKED_TAIL].contains(&wrapped.len()) {
        return Err(CryptoError::InvalidEnvelope(format!(
            "wrapped object secret is {} bytes, expected {WRAPPED_LEN}, or {PACKED_TAIL} more",
            wrapped.len()
        )));
    }
    let mut e = [0u8; 8];
    e.copy_from_slice(&wrapped[..8]);
    Ok(kiseki_common::tenancy::KeyEpoch(u64::from_le_bytes(e)))
}

/// Unwrap an object secret. Fails on a KEK of another epoch, a wrong KEK,
/// another object's id, or any tampering.
///
/// # Errors
/// Malformed blob, epoch mismatch, or AEAD verification failure.
pub fn unwrap_object_secret(
    aead: &Aead,
    kek: &crate::keys::TenantKek,
    object_id: &[u8],
    wrapped: &[u8],
) -> Result<ObjectSecret, CryptoError> {
    if wrapped_secret_epoch(wrapped)? != kek.epoch {
        return Err(CryptoError::TenantKeyFailed);
    }
    let mut nonce = [0u8; crate::aead::GCM_NONCE_LEN];
    nonce.copy_from_slice(&wrapped[8..8 + crate::aead::GCM_NONCE_LEN]);
    // I-O3: the KEK where it is locked, not an unlocked stack copy.
    let key = kek.locked_key();
    let pt = Zeroizing::new(aead.open(
        key,
        &nonce,
        &wrapped[8 + crate::aead::GCM_NONCE_LEN..WRAPPED_LEN],
        &wrap_aad(object_id, packed_len(wrapped)),
    )?);
    let mut s = [0u8; 32];
    s.copy_from_slice(&pt);
    Ok(ObjectSecret::from_bytes(s))
}

/// Both stages: the object's DEK and its convergent GCM nonce.
///
/// # Errors
/// HKDF failed.
pub fn derive_object_dek_and_nonce(
    master: &SystemMasterKey,
    object_id: &[u8],
    secret: &ObjectSecret,
) -> Result<(Zeroizing<[u8; 32]>, [u8; 12]), CryptoError> {
    let sys_key = hkdf32(master.material(), object_id, SYS_INFO)?;
    let mut ikm = Zeroizing::new([0u8; 64]);
    ikm[..32].copy_from_slice(&*sys_key);
    ikm[32..].copy_from_slice(&*secret.0);
    let prk = Salt::new(HKDF_SHA256, object_id).extract(&*ikm);
    let mut dek = Zeroizing::new([0u8; 32]);
    prk.expand(&[DEK_INFO], Len32)
        .and_then(|okm| okm.fill(&mut *dek))
        .map_err(|_| CryptoError::HkdfFailed)?;
    let mut nonce = [0u8; 12];
    prk.expand(&[NONCE_INFO], Len12)
        .and_then(|okm| okm.fill(&mut nonce))
        .map_err(|_| CryptoError::HkdfFailed)?;
    Ok((dek, nonce))
}

/// Seal a chunk under Rev 2. The envelope carries no secret: a chunk's
/// wrapped secret travels on the chunk reference (ADR-003 Rev 2, so the
/// envelope attributes no tenant, ADR-017).
///
/// # Errors
/// Derivation or AEAD failed.
pub fn seal_object(
    aead: &Aead,
    master: &SystemMasterKey,
    chunk_id: &ChunkId,
    secret: &ObjectSecret,
    plaintext: &[u8],
) -> Result<Envelope, CryptoError> {
    let (dek, nonce) = derive_object_dek_and_nonce(master, &chunk_id.0, secret)?;
    let mut ct = aead.seal_with_nonce(&dek, nonce, plaintext, &chunk_id.0)?;
    let tag_start = ct.len() - GCM_TAG_LEN;
    let mut auth_tag = [0u8; GCM_TAG_LEN];
    auth_tag.copy_from_slice(&ct[tag_start..]);
    ct.truncate(tag_start);
    Ok(Envelope {
        ciphertext: ct,
        auth_tag,
        nonce,
        system_epoch: master.epoch,
        tenant_epoch: None,
        tenant_wrapped_material: None,
        chunk_id: *chunk_id,
    })
}

/// Open a chunk sealed by [`seal_object`]. A Rev 1 envelope, a wrong
/// master key or a wrong secret all fail authentication; nothing is
/// misread.
///
/// # Errors
/// Derivation failed, or the AEAD did not verify.
pub fn open_object(
    aead: &Aead,
    master: &SystemMasterKey,
    secret: &ObjectSecret,
    envelope: &Envelope,
) -> Result<Vec<u8>, CryptoError> {
    let (dek, _) = derive_object_dek_and_nonce(master, &envelope.chunk_id.0, secret)?;
    let Envelope {
        nonce, auth_tag, ..
    } = envelope;
    open_with_dek(
        aead,
        &dek,
        &envelope.chunk_id,
        nonce,
        auth_tag,
        &envelope.ciphertext,
    )
}

/// Open what [`seal_object`] sealed for `chunk_id`, with its key alone: what a client does that
/// was given one (`I-NG6c`).
///
/// # Errors
/// It is not that chunk, or this is not its key.
pub fn open_with_dek(
    aead: &Aead,
    dek: &Zeroizing<[u8; 32]>,
    chunk_id: &ChunkId,
    nonce: &[u8; GCM_NONCE_LEN],
    tag: &[u8; GCM_TAG_LEN],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let mut sealed = Vec::with_capacity(ciphertext.len() + GCM_TAG_LEN);
    sealed.extend_from_slice(ciphertext);
    sealed.extend_from_slice(tag);
    aead.open(dek, nonce, &sealed, &chunk_id.0)
}

struct Len32;
impl aws_lc_rs::hkdf::KeyType for Len32 {
    fn len(&self) -> usize {
        32
    }
}

struct Len12;
impl aws_lc_rs::hkdf::KeyType for Len12 {
    fn len(&self) -> usize {
        12
    }
}
