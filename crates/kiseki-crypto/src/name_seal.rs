//! Sealing object names and attributes at rest (`I-L7`, D26e).
//!
//! The composition store finds an object by a keyed token of its name and
//! keeps the name itself sealed. All keys come from the tenant root, which
//! outlives KEK and master key rotations, so a stored row never needs to be
//! sealed again:
//!
//! ```text
//! token_key, seal_key, attr_key, check = HKDF-SHA256(root, one label each)
//! token  = HMAC-SHA256(token_key, namespace_id || name)
//! sealed = AES-256-GCM(HKDF-SHA256(seal_key, salt = token), nonce = 0, name)
//! ```
//!
//! **Fixed nonce.** A token determines its name, so each derived key seals
//! exactly one plaintext, which is what [`Aead::seal_with_nonce`] requires.
//! A random nonce under one long-lived key would pass the 2^32 limit within
//! a day in a busy namespace. It also makes replicas byte-identical.
//!
//! **An attribute can change** while its object keeps its id, so
//! [`NameKeys::seal_attribute`] draws a random nonce under a key derived
//! per object.
//!
//! **What a token shows.** That a name is used again in its namespace
//! (`theorem.md` D12 (d), G45), and nothing across namespaces or tenants.

use aws_lc_rs::hmac;

use crate::aead::{Aead, GCM_NONCE_LEN};
use crate::error::CryptoError;
use crate::keys::LockedSecret32;
use crate::object_key::hkdf32;

const ROOT_SALT: &[u8] = b"kiseki 2026-12-23 stored-names v1";
const TOKEN_INFO: &[u8] = b"name-token";
const SEAL_INFO: &[u8] = b"name-seal";
const ATTR_INFO: &[u8] = b"attribute-seal";
const CHECK_INFO: &[u8] = b"root-check";
const NAME_ROW_INFO: &[u8] = b"name-row";
const ATTR_ROW_INFO: &[u8] = b"attribute-row";
const RIGHTS_ROW_INFO: &[u8] = b"rights-row";

/// One tenant's keys for stored names and attributes. Tenant key material
/// (`I-K15`): held only as long as the root it is derived from, and locked
/// in memory like it (`I-O3`, D26c).
pub struct NameKeys {
    token: LockedSecret32,
    seal: LockedSecret32,
    attr: LockedSecret32,
    check: [u8; 32],
}

impl std::fmt::Debug for NameKeys {
    // I-K8: never print key material.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NameKeys(..)")
    }
}

impl NameKeys {
    /// The keys under tenant root `root`.
    ///
    /// # Errors
    /// Key derivation failed.
    pub fn derive(root: &[u8; 32]) -> Result<Self, CryptoError> {
        let key = |info| hkdf32(root, ROOT_SALT, info);
        Ok(Self {
            token: LockedSecret32::new(*key(TOKEN_INFO)?),
            seal: LockedSecret32::new(*key(SEAL_INFO)?),
            attr: LockedSecret32::new(*key(ATTR_INFO)?),
            check: *key(CHECK_INFO)?,
        })
    }

    /// Whether every key here is locked in memory.
    #[must_use]
    pub fn mlocked(&self) -> bool {
        self.token.mlocked() && self.seal.mlocked() && self.attr.mlocked()
    }

    /// A public value that tells one root from another. A store keeps it, so
    /// that a changed root is refused and not read as an empty namespace.
    #[must_use]
    pub fn check(&self) -> [u8; 32] {
        self.check
    }

    /// The token `name` is looked up by in `namespace`.
    #[must_use]
    pub fn token(&self, namespace: &[u8; 16], name: &str) -> [u8; 32] {
        let key = hmac::Key::new(hmac::HMAC_SHA256, self.token.as_bytes());
        let mut mac = hmac::Context::with_key(&key);
        // Fixed width first, so no two (namespace, name) pairs collide.
        mac.update(namespace);
        mac.update(name.as_bytes());
        let tag = mac.sign();
        let mut out = [0u8; 32];
        out.copy_from_slice(tag.as_ref());
        out
    }

    /// `name`, sealed. `token` must be [`Self::token`] of that same name:
    /// the nonce is fixed, and only the token keeps two names off one key.
    ///
    /// # Errors
    /// Key derivation or sealing failed.
    pub fn seal_name(&self, token: &[u8; 32], name: &str) -> Result<Vec<u8>, CryptoError> {
        let key = hkdf32(self.seal.as_bytes(), token, NAME_ROW_INFO)?;
        Aead::new().seal_with_nonce(&key, [0; GCM_NONCE_LEN], name.as_bytes(), token)
    }

    /// The name [`Self::seal_name`] sealed under `token`.
    ///
    /// # Errors
    /// `sealed` was not sealed under these keys and `token`.
    pub fn open_name(&self, token: &[u8; 32], sealed: &[u8]) -> Result<String, CryptoError> {
        let key = hkdf32(self.seal.as_bytes(), token, NAME_ROW_INFO)?;
        let name = Aead::new().open(&key, &[0; GCM_NONCE_LEN], sealed, token)?;
        String::from_utf8(name).map_err(|_| CryptoError::AuthenticationFailed)
    }

    /// `value`, an attribute of `object`, sealed as `nonce || ciphertext`.
    ///
    /// # Errors
    /// Key derivation, the CSPRNG or sealing failed.
    pub fn seal_attribute(&self, object: &[u8; 16], value: &str) -> Result<Vec<u8>, CryptoError> {
        self.seal_for(object, ATTR_ROW_INFO, value.as_bytes())
    }

    /// The attribute [`Self::seal_attribute`] sealed for `object`.
    ///
    /// # Errors
    /// `sealed` was not sealed under these keys for `object`.
    pub fn open_attribute(&self, object: &[u8; 16], sealed: &[u8]) -> Result<String, CryptoError> {
        let value = self.open_for(object, ATTR_ROW_INFO, sealed)?;
        String::from_utf8(value).map_err(|_| CryptoError::AuthenticationFailed)
    }

    /// The rights list of `object`, sealed as [`Self::seal_attribute`] does,
    /// under a key of its own: no other attribute opens as one.
    ///
    /// # Errors
    /// As [`Self::seal_attribute`].
    pub fn seal_rights(&self, object: &[u8; 16], list: &[u8]) -> Result<Vec<u8>, CryptoError> {
        self.seal_for(object, RIGHTS_ROW_INFO, list)
    }

    /// The list that [`Self::seal_rights`] sealed for `object`.
    ///
    /// # Errors
    /// As [`Self::open_attribute`].
    pub fn open_rights(&self, object: &[u8; 16], sealed: &[u8]) -> Result<Vec<u8>, CryptoError> {
        self.open_for(object, RIGHTS_ROW_INFO, sealed)
    }

    fn seal_for(&self, object: &[u8; 16], what: &[u8], v: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let key = hkdf32(self.attr.as_bytes(), object, what)?;
        let (sealed, nonce) = Aead::new().seal(&key, v, object)?;
        let mut out = nonce.to_vec();
        out.extend_from_slice(&sealed);
        Ok(out)
    }

    fn open_for(&self, object: &[u8; 16], what: &[u8], v: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let (nonce, body) = v
            .split_first_chunk::<GCM_NONCE_LEN>()
            .ok_or(CryptoError::AuthenticationFailed)?;
        let key = hkdf32(self.attr.as_bytes(), object, what)?;
        Aead::new().open(&key, nonce, body, object)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NS: [u8; 16] = [1; 16];

    fn keys(root: u8) -> NameKeys {
        NameKeys::derive(&[root; 32]).unwrap()
    }

    #[test]
    fn a_name_opens_only_under_its_own_token_and_root() {
        let k = keys(7);
        let token = k.token(&NS, "patients/42.dcm");
        let sealed = k.seal_name(&token, "patients/42.dcm").unwrap();
        assert_eq!(k.open_name(&token, &sealed).unwrap(), "patients/42.dcm");
        assert!(!sealed.windows(8).any(|w| w == b"patients"));

        let other = k.token(&NS, "patients/43.dcm");
        assert!(k.open_name(&other, &sealed).is_err(), "row swapped");
        assert!(keys(8).open_name(&token, &sealed).is_err(), "other root");
        let mut bad = sealed.clone();
        bad[0] ^= 1;
        assert!(k.open_name(&token, &bad).is_err(), "tampered");
    }

    /// D12 (d): equal within a namespace, unlinkable across namespaces and
    /// tenants. Replicas must agree, so token and seal are deterministic.
    #[test]
    fn a_token_links_a_name_only_within_one_namespace_of_one_tenant() {
        let k = keys(7);
        let token = k.token(&NS, "a");
        assert_eq!(token, keys(7).token(&NS, "a"));
        assert_eq!(
            k.seal_name(&token, "a").unwrap(),
            keys(7).seal_name(&token, "a").unwrap()
        );
        assert_ne!(token, k.token(&NS, "b"));
        assert_ne!(token, k.token(&[2; 16], "a"), "other namespace");
        assert_ne!(token, keys(8).token(&NS, "a"), "other tenant");
    }

    /// Two names of equal length must not share a keystream: with a fixed
    /// nonce that is what a shared key would show.
    #[test]
    fn two_names_never_share_a_keystream() {
        let k = keys(7);
        let seal = |n: &str| k.seal_name(&k.token(&NS, n), n).unwrap();
        let (a, b) = (seal("aaaaaaaa"), seal("bbbbbbbb"));
        let xor: Vec<u8> = a.iter().zip(&b).take(8).map(|(x, y)| x ^ y).collect();
        assert_ne!(xor, vec![b'a' ^ b'b'; 8]);
    }

    #[test]
    fn an_attribute_is_bound_to_its_object_and_freshly_sealed() {
        let k = keys(7);
        let one = k.seal_attribute(&[1; 16], "image/png").unwrap();
        let two = k.seal_attribute(&[1; 16], "image/png").unwrap();
        assert_ne!(one, two, "a new nonce each time");
        assert_eq!(k.open_attribute(&[1; 16], &one).unwrap(), "image/png");
        assert!(k.open_attribute(&[2; 16], &one).is_err());
        assert!(k.open_attribute(&[1; 16], &one[..5]).is_err());

        // One cannot be put in the place of the other.
        let list = k.seal_rights(&[1; 16], b"image/png").unwrap();
        assert_eq!(k.open_rights(&[1; 16], &list).unwrap(), b"image/png");
        assert!(k.open_rights(&[2; 16], &list).is_err());
        assert!(k.open_rights(&[1; 16], &one).is_err());
        assert!(k.open_attribute(&[1; 16], &list).is_err());
    }

    #[test]
    fn the_check_value_tells_roots_apart_and_is_not_a_key() {
        let k = keys(7);
        assert_eq!(k.check(), keys(7).check());
        assert_ne!(k.check(), keys(8).check());
        assert_ne!(&k.check(), k.token.as_bytes());
        assert_ne!(&k.check(), k.seal.as_bytes());
        assert_ne!(&k.check(), k.attr.as_bytes());
    }
}
