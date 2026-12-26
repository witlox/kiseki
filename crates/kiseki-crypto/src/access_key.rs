//! The secret of an S3 access key (ADR-058 D1): derived from the tenant's
//! root, so that no node and no backup stores it, and a crypto-shred ends it.

use zeroize::Zeroizing;

use crate::error::CryptoError;
use crate::object_key::hkdf32;

const INFO: &[u8] = b"kiseki/s3-access-key/v1";

/// The secret of `tenant`'s access key `id`, before it is written in base64.
/// `root` is that tenant's.
///
/// # Errors
/// Key derivation failed.
pub fn access_key_secret(
    root: &[u8; 32],
    tenant: &[u8; 16],
    id: &str,
) -> Result<Zeroizing<[u8; 30]>, CryptoError> {
    // The tenant has a fixed width, so no two (tenant, id) are one text.
    let info = [INFO, tenant, id.as_bytes()].concat();
    let long = hkdf32(root, &[], &info)?;
    let mut secret = Zeroizing::new([0; 30]);
    secret.copy_from_slice(&long[..30]);
    Ok(secret)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A changed derivation would end every key that was issued. The expected
    /// value is from another implementation of HKDF (Python's `hmac`).
    #[test]
    fn the_secret_is_the_one_of_the_adr() {
        let secret = access_key_secret(&[7; 32], &[1; 16], "KSABCDEFGHIJKLMNOPQR").unwrap();
        assert_eq!(*secret, EXPECTED);
        for other in [
            access_key_secret(&[8; 32], &[1; 16], "KSABCDEFGHIJKLMNOPQR"),
            access_key_secret(&[7; 32], &[2; 16], "KSABCDEFGHIJKLMNOPQR"),
            access_key_secret(&[7; 32], &[1; 16], "KSABCDEFGHIJKLMNOPQS"),
        ] {
            assert_ne!(*other.unwrap(), EXPECTED);
        }
    }

    const EXPECTED: [u8; 30] = [
        0x28, 0xf5, 0x86, 0xdd, 0xf0, 0x1b, 0x76, 0x68, 0xe9, 0x21, 0x72, 0x52, 0xcf, 0x15, 0xac,
        0x59, 0x12, 0x8b, 0x3a, 0xb3, 0xde, 0x3d, 0xf7, 0xe3, 0x0a, 0xe7, 0x5e, 0x23, 0x5b, 0xaa,
    ];
}
