//! The keys of a tenant with a key of its own (ADR-028, "As built", P1): a node derives them from
//! the half that the tenant key group holds and a share that only the tenant's provider can
//! unwrap. Neither alone says anything about them.

use zeroize::Zeroizing;

use crate::error::CryptoError;
use crate::object_key::hkdf32;

const KEK: &[u8] = b"kiseki-own-key-kek-v1";
const ROOT: &[u8] = b"kiseki-own-key-root-v1";
const CHECK: &[u8] = b"kiseki-own-key-check-v1";

fn of_both(
    half: &[u8; 32],
    share: &[u8; 32],
    info: &[u8],
) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    // Both have a fixed width, so no two pairs are one text.
    let mut both = Zeroizing::new([0u8; 64]);
    both[..32].copy_from_slice(half);
    both[32..].copy_from_slice(share);
    hkdf32(&*both, &[], info)
}

/// The tenant's KEK of `epoch`.
///
/// # Errors
/// Key derivation failed.
pub fn kek(
    half: &[u8; 32],
    share: &[u8; 32],
    tenant: &[u8; 16],
    epoch: u64,
) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    of_both(
        half,
        share,
        &[KEK, tenant, &epoch.to_be_bytes()[..]].concat(),
    )
}

/// The tenant's root. It has no epoch: a rotation of the KEK must leave names, dedup and
/// credentials as they are.
///
/// # Errors
/// Key derivation failed.
pub fn root(
    half: &[u8; 32],
    share: &[u8; 32],
    tenant: &[u8; 16],
) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    of_both(half, share, &[ROOT, &tenant[..]].concat())
}

/// What the key group keeps of the share, to tell it from any other.
///
/// # Errors
/// Key derivation failed.
pub fn check(share: &[u8; 32], tenant: &[u8; 16]) -> Result<[u8; 32], CryptoError> {
    hkdf32(share, &[], &[CHECK, &tenant[..]].concat()).map(|check| *check)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HALF: [u8; 32] = [7; 32];
    const SHARE: [u8; 32] = [9; 32];
    const TENANT: [u8; 16] = [1; 16];

    /// Computed apart from this code, by RFC 5869 with Python's hmac: what is stored under these
    /// keys can be read by every later version.
    #[test]
    fn they_are_the_same_in_every_version() {
        let hex = |bytes: &[u8]| {
            let digits = bytes.iter().flat_map(|b| [b >> 4, b & 15]);
            let digits = digits.map(|d| char::from_digit(u32::from(d), 16).unwrap());
            digits.collect::<String>()
        };
        assert_eq!(
            hex(&*kek(&HALF, &SHARE, &TENANT, 3).unwrap()),
            "f1073ff8a0555b42285eafc4112dfad22451a48ef39ecbcf429d5ae1e9520c7f"
        );
        assert_eq!(
            hex(&*root(&HALF, &SHARE, &TENANT).unwrap()),
            "751f7cdc71cc5d2f2ef7ff9f52a8640483bfbe18dbf68065671ff4ec44f0d783"
        );
        assert_eq!(
            hex(&check(&SHARE, &TENANT).unwrap()),
            "7192cb98499e5de28a05e3293bff01b7c97e5101ef016ee16a533bc92e512e31"
        );
    }

    #[test]
    fn each_part_matters() {
        let (other, another) = ([8; 32], [2; 16]);
        let one = kek(&HALF, &SHARE, &TENANT, 3).unwrap();
        for differs in [
            kek(&other, &SHARE, &TENANT, 3),
            kek(&HALF, &other, &TENANT, 3),
            kek(&HALF, &SHARE, &another, 3),
            kek(&HALF, &SHARE, &TENANT, 4),
            kek(&SHARE, &HALF, &TENANT, 3),
            root(&HALF, &SHARE, &TENANT),
        ] {
            assert_ne!(*one, *differs.unwrap());
        }
        let one = root(&HALF, &SHARE, &TENANT).unwrap();
        for differs in [
            root(&other, &SHARE, &TENANT),
            root(&HALF, &other, &TENANT),
            root(&HALF, &SHARE, &another),
        ] {
            assert_ne!(*one, *differs.unwrap());
        }
        let one = check(&SHARE, &TENANT).unwrap();
        assert_ne!(one, check(&other, &TENANT).unwrap());
        assert_ne!(one, check(&SHARE, &another).unwrap());
    }
}
