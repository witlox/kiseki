//! Short-lived S3 keys (ADR-059 D4): the session token that says who a key was given
//! to, and the key's secret. Both come from the tenant's root, so that nothing is stored
//! and a crypto-shred ends them all.

use aws_lc_rs::digest::{digest, SHA256};
use zeroize::Zeroizing;

use crate::aead::{Aead, GCM_NONCE_LEN, GCM_TAG_LEN};
use crate::error::CryptoError;
use crate::object_key::hkdf32;

const SEAL_INFO: &[u8] = b"kiseki/s3-session/seal/v1";
const SECRET_INFO: &[u8] = b"kiseki/s3-session/secret/v1";
/// The form of the token, and of what is sealed in it.
const VERSION: u8 = 1;
/// Version and tenant, which anybody can read.
const HEAD: usize = 1 + 16;

/// A token that only `tenant`'s root opens, with `what` in it. `root` is that tenant's.
///
/// # Errors
/// There are no random bytes, or key derivation failed.
pub fn seal_session(
    root: &[u8; 32],
    tenant: &[u8; 16],
    what: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let key = hkdf32(root, &[], SEAL_INFO)?;
    let mut token = [&[VERSION], &tenant[..]].concat();
    let (sealed, nonce) = Aead::new().seal(&key, what, &token)?;
    token.extend(nonce);
    token.extend(sealed);
    Ok(token)
}

/// The tenant that `token` names, if it has the form of one. It says so itself: nothing
/// holds before [`open_session`].
#[must_use]
pub fn session_tenant(token: &[u8]) -> Option<[u8; 16]> {
    let long_enough = token.len() >= HEAD + GCM_NONCE_LEN + GCM_TAG_LEN;
    let (version, rest) = token.split_first()?;
    let tenant = rest.first_chunk()?;
    (long_enough && *version == VERSION).then_some(*tenant)
}

/// What is in `token`, if it was sealed for its tenant with `root`.
///
/// # Errors
/// It was not, or somebody changed it.
pub fn open_session(root: &[u8; 32], token: &[u8]) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    const BROKEN: CryptoError = CryptoError::AuthenticationFailed;
    session_tenant(token).ok_or(BROKEN)?;
    let (head, rest) = token.split_at(HEAD);
    let (nonce, sealed) = rest.split_first_chunk().ok_or(BROKEN)?;
    let key = hkdf32(root, &[], SEAL_INFO)?;
    Aead::new()
        .open(&key, nonce, sealed, head)
        .map(Zeroizing::new)
}

/// The secret of the key that goes with `token`, before it is written in base64.
///
/// # Errors
/// Key derivation failed.
pub fn session_secret(
    root: &[u8; 32],
    tenant: &[u8; 16],
    token: &[u8],
) -> Result<Zeroizing<[u8; 30]>, CryptoError> {
    let token = digest(&SHA256, token);
    let info = [SECRET_INFO, tenant, token.as_ref()].concat();
    let long = hkdf32(root, &[], &info)?;
    let mut secret = Zeroizing::new([0; 30]);
    secret.copy_from_slice(&long[..30]);
    Ok(secret)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: [u8; 32] = [7; 32];
    const TENANT: [u8; 16] = [1; 16];

    #[test]
    fn only_the_tenants_root_opens_a_token() {
        let token = seal_session(&ROOT, &TENANT, b"alice").unwrap();
        assert_eq!(session_tenant(&token), Some(TENANT));
        assert_eq!(**open_session(&ROOT, &token).unwrap(), *b"alice");
        assert!(open_session(&[8; 32], &token).is_err());
        // Not one byte can be another, the version and the tenant included.
        for at in 0..token.len() {
            let mut other = token.clone();
            other[at] ^= 1;
            assert!(open_session(&ROOT, &other).is_err(), "byte {at}");
        }
        for short in 0..token.len() {
            assert!(open_session(&ROOT, &token[..short]).is_err());
        }
        assert_eq!(session_tenant(&token[..HEAD + 27]), None);
    }

    /// Two tokens with the same content are two, and so have two secrets.
    #[test]
    fn no_two_tokens_are_the_same() {
        let made = || seal_session(&ROOT, &TENANT, b"alice").unwrap();
        assert_ne!(made(), made());
    }

    /// The expected value is from another implementation of HKDF (Python's `hmac`).
    #[test]
    fn the_secret_is_the_one_of_the_adr() {
        let secret = session_secret(&ROOT, &TENANT, b"a session token").unwrap();
        assert_eq!(*secret, EXPECTED);
        for other in [
            session_secret(&[8; 32], &TENANT, b"a session token"),
            session_secret(&ROOT, &[2; 16], b"a session token"),
            session_secret(&ROOT, &TENANT, b"a session tokeN"),
        ] {
            assert_ne!(*other.unwrap(), EXPECTED);
        }
    }

    const EXPECTED: [u8; 30] = [
        0x23, 0x0c, 0xad, 0x0f, 0x7e, 0x99, 0x00, 0x9f, 0xe4, 0xe6, 0x18, 0x5a, 0x47, 0xe5, 0xa5,
        0xfa, 0x34, 0x5a, 0x6a, 0x51, 0xe4, 0x43, 0x0d, 0xad, 0xc2, 0xe9, 0x7c, 0x22, 0xba, 0x20,
    ];
}
