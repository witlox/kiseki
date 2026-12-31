//! Whose a client's cache is (`I-Acc6`, ADR-031 §12 K8): 16 bytes that stand for one of a tenant.
//! They are derived from the tenant's root, so nobody can tell from them who it is by trying names
//! (`I-Acc8`).

use crate::error::CryptoError;
use crate::object_key::hkdf32;

const INFO: &[u8] = b"kiseki/client-cache-owner/v1";

/// What stands for `who` of `tenant`, the same at every node. `root` is that tenant's. No two may
/// have the same `who`.
///
/// # Errors
/// Key derivation failed.
pub fn cache_owner(
    root: &[u8; 32],
    tenant: &[u8; 16],
    who: &[u8],
) -> Result<[u8; 16], CryptoError> {
    // The tenant has a fixed width, so no two (tenant, who) are one text.
    let long = hkdf32(root, &[], &[INFO, tenant, who].concat())?;
    let mut owner = [0; 16];
    owner.copy_from_slice(&long[..16]);
    Ok(owner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_of_each_tenant_has_another() {
        let of = |root, tenant, who: &[u8]| cache_owner(&[root; 32], &[tenant; 16], who).unwrap();
        let alice = of(7, 1, b"alice");
        assert_eq!(alice, of(7, 1, b"alice"));
        for other in [of(8, 1, b"alice"), of(7, 2, b"alice"), of(7, 1, b"bob")] {
            assert_ne!(alice, other);
        }
        // Computed apart from this code, by RFC 5869 with Python's hmac: nodes of another version
        // say the same.
        let known = 0x2ce4_61a3_37d5_f765_bb98_56b0_b006_d4ac_u128;
        assert_eq!(alice, known.to_be_bytes());
    }
}
