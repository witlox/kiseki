//! AES-256-GCM authenticated encryption (I-K7).
//!
//! Uses `aws-lc-rs` for FIPS-validated AEAD. Nonces are 96-bit,
//! generated from a CSPRNG. The caller must ensure nonce uniqueness
//! per key — in practice, each (`master_key`, `chunk_id`) pair yields a
//! unique derived DEK, so a random nonce is safe (collision probability
//! negligible at chunk-level granularity).

use aws_lc_rs::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use zeroize::Zeroizing;

use crate::error::CryptoError;

/// Nonce length for AES-256-GCM (96 bits / 12 bytes).
pub const GCM_NONCE_LEN: usize = NONCE_LEN;

/// Authentication tag length for AES-256-GCM (128 bits / 16 bytes).
pub const GCM_TAG_LEN: usize = 16;

/// A new key from the CSPRNG.
///
/// # Errors
/// The CSPRNG failed.
pub fn random_key() -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    let mut key = Zeroizing::new([0; 32]);
    aws_lc_rs::rand::fill(&mut *key).map_err(|_| CryptoError::NonceGenerationFailed)?;
    Ok(key)
}

/// What shows that `sealed` is, byte for byte, what the holder of `key` sent as the piece at `place`
/// of an answer (ADR-056 L3): the tag of AES-256-GCM over no content, with the piece as the data
/// that goes along. Who knows the piece's own key can make another ciphertext that opens; without
/// this key they cannot make this. The key is random, and for one answer.
///
/// # Errors
/// The library cannot do it.
pub fn vouch(
    key: &Zeroizing<[u8; 32]>,
    place: u32,
    sealed: &[u8],
) -> Result<[u8; 16], CryptoError> {
    let tag = Aead::new().seal_with_nonce(key, at(place), &[], sealed)?;
    tag.try_into()
        .map_err(|_| CryptoError::AuthenticationFailed)
}

/// Whether `tag` is what [`vouch`] made for it.
#[must_use]
pub fn is_vouched(key: &Zeroizing<[u8; 32]>, place: u32, sealed: &[u8], tag: &[u8; 16]) -> bool {
    Aead::new().open(key, &at(place), tag, sealed).is_ok()
}

/// Both sides know it, so it is not sent, and a piece in another's place does not pass.
fn at(place: u32) -> [u8; GCM_NONCE_LEN] {
    let mut nonce = [0; GCM_NONCE_LEN];
    nonce[GCM_NONCE_LEN - 4..].copy_from_slice(&place.to_be_bytes());
    nonce
}

/// AEAD wrapper around `aws-lc-rs` AES-256-GCM.
pub struct Aead {
    _private: (),
}

impl Aead {
    /// Create a new AEAD instance.
    #[must_use]
    pub fn new() -> Self {
        Self { _private: () }
    }

    /// Encrypt `plaintext` with `key`, returning `(ciphertext_with_tag, nonce)`.
    ///
    /// The ciphertext includes the 16-byte authentication tag appended.
    /// The `aad` (additional authenticated data) is authenticated but
    /// not encrypted — use it for the chunk ID and envelope metadata.
    pub fn seal(
        &self,
        key: &Zeroizing<[u8; 32]>,
        plaintext: &[u8],
        aad: &[u8],
    ) -> Result<(Vec<u8>, [u8; GCM_NONCE_LEN]), CryptoError> {
        let unbound =
            UnboundKey::new(&AES_256_GCM, key.as_ref()).map_err(|_| CryptoError::HkdfFailed)?;
        let sealing_key = LessSafeKey::new(unbound);

        // Generate random nonce via aws-lc-rs CSPRNG.
        let mut nonce_bytes = [0u8; GCM_NONCE_LEN];
        aws_lc_rs::rand::fill(&mut nonce_bytes).map_err(|_| CryptoError::NonceGenerationFailed)?;
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);

        // Encrypt in-place: plaintext + space for tag.
        let mut in_out = plaintext.to_vec();
        sealing_key
            .seal_in_place_append_tag(nonce, Aad::from(aad), &mut in_out)
            .map_err(|_| CryptoError::AuthenticationFailed)?;

        Ok((in_out, nonce_bytes))
    }

    /// Seal with a **caller-supplied** nonce (ADR-044 convergent
    /// encryption). The caller MUST guarantee the `(key, nonce)` pair is
    /// never reused across distinct plaintexts. Kiseki satisfies this by
    /// deriving BOTH the key and the nonce from the content-addressed
    /// `chunk_id`, so each key seals exactly one plaintext (the content
    /// that hashes to that `chunk_id`). Do not use this with a key that
    /// seals more than one distinct plaintext.
    pub fn seal_with_nonce(
        &self,
        key: &Zeroizing<[u8; 32]>,
        nonce_bytes: [u8; GCM_NONCE_LEN],
        plaintext: &[u8],
        aad: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        let unbound =
            UnboundKey::new(&AES_256_GCM, key.as_ref()).map_err(|_| CryptoError::HkdfFailed)?;
        let sealing_key = LessSafeKey::new(unbound);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);

        let mut in_out = plaintext.to_vec();
        sealing_key
            .seal_in_place_append_tag(nonce, Aad::from(aad), &mut in_out)
            .map_err(|_| CryptoError::AuthenticationFailed)?;

        Ok(in_out)
    }

    /// Decrypt `ciphertext_with_tag` using `key` and `nonce`.
    ///
    /// Returns the plaintext. Fails if the authentication tag does not
    /// verify (tampered ciphertext, wrong key, wrong AAD).
    pub fn open(
        &self,
        key: &Zeroizing<[u8; 32]>,
        nonce_bytes: &[u8; GCM_NONCE_LEN],
        ciphertext_with_tag: &[u8],
        aad: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        let unbound =
            UnboundKey::new(&AES_256_GCM, key.as_ref()).map_err(|_| CryptoError::HkdfFailed)?;
        let opening_key = LessSafeKey::new(unbound);

        let nonce = Nonce::assume_unique_for_key(*nonce_bytes);

        let mut in_out = ciphertext_with_tag.to_vec();
        let plaintext = opening_key
            .open_in_place(nonce, Aad::from(aad), &mut in_out)
            .map_err(|_| CryptoError::AuthenticationFailed)?;

        Ok(plaintext.to_vec())
    }
}

impl Default for Aead {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Another ciphertext, place, key or seal does not pass.
    #[test]
    fn only_what_was_vouched_for_passes() {
        let (key, other) = (random_key().unwrap(), random_key().unwrap());
        for piece in [&b""[..], b"some ciphertext"] {
            let seal = vouch(&key, 1, piece).unwrap();
            assert!(is_vouched(&key, 1, piece, &seal));
            assert!(!is_vouched(&other, 1, piece, &seal));
            assert!(!is_vouched(&key, 1 << 24, piece, &seal));
            assert!(!is_vouched(&key, 1, &[piece, b"x"].concat(), &seal));
            let mut changed = seal;
            changed[15] ^= 1;
            assert!(!is_vouched(&key, 1, piece, &changed));
        }
    }

    /// Another program has to make the same (ADR-056 L3).
    #[test]
    fn a_seal_is_the_tag_over_no_content() {
        let key = Zeroizing::new([7; 32]);
        let at = [0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4];
        let tag = Aead::new().seal_with_nonce(&key, at, &[], b"piece");
        assert_eq!(vouch(&key, 0x0102_0304, b"piece").unwrap(), *tag.unwrap());
    }
}
