//! A note that this cluster gives out and gets back, and does not keep: who it is about is
//! sealed in it with a key from the tenant's root, so a crypto-shred ends them all
//! (ADR-059 D3, D4). The key differs by what the note is for.

use zeroize::Zeroizing;

use crate::aead::{Aead, GCM_NONCE_LEN, GCM_TAG_LEN};
use crate::error::CryptoError;
use crate::object_key::hkdf32;

/// The form of a note, and of what is sealed in it.
const VERSION: u8 = 1;
/// Version and tenant, which anybody can read.
const HEAD: usize = 1 + 16;

pub(crate) fn seal(
    root: &[u8; 32],
    purpose: &[u8],
    tenant: &[u8; 16],
    what: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let key = hkdf32(root, &[], purpose)?;
    let mut note = [&[VERSION], &tenant[..]].concat();
    let (sealed, nonce) = Aead::new().seal(&key, what, &note)?;
    note.extend(nonce);
    note.extend(sealed);
    Ok(note)
}

/// The tenant that `note` says it is of.
pub(crate) fn tenant(note: &[u8]) -> Option<[u8; 16]> {
    let long_enough = note.len() >= HEAD + GCM_NONCE_LEN + GCM_TAG_LEN;
    let (version, rest) = note.split_first()?;
    let tenant = rest.first_chunk()?;
    (long_enough && *version == VERSION).then_some(*tenant)
}

pub(crate) fn open(
    root: &[u8; 32],
    purpose: &[u8],
    note: &[u8],
) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    const BROKEN: CryptoError = CryptoError::AuthenticationFailed;
    tenant(note).ok_or(BROKEN)?;
    let (head, rest) = note.split_at(HEAD);
    let (nonce, sealed) = rest.split_first_chunk().ok_or(BROKEN)?;
    let key = hkdf32(root, &[], purpose)?;
    Aead::new()
        .open(&key, nonce, sealed, head)
        .map(Zeroizing::new)
}
