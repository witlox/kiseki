//! Who did something, in a record of the audit log: sealed with a key from the tenant's root,
//! so a crypto-shred takes it out of records that outlive it (`I-Acc8`, ADR-009).

use zeroize::Zeroizing;

use crate::error::CryptoError;
use crate::note;

/// Not that of a session token or of a pass: none of them can be used as another.
const SEAL_INFO: &[u8] = b"kiseki/audit-identity/seal/v1";

/// `who`, so that only `tenant`'s root opens it. `root` is that tenant's.
///
/// # Errors
/// There are no random bytes, or key derivation failed.
pub fn seal_identity(
    root: &[u8; 32],
    tenant: &[u8; 16],
    who: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    note::seal(root, SEAL_INFO, tenant, who)
}

/// Who is in `sealed`, if it was sealed for its tenant with `root`.
///
/// # Errors
/// It was not, or somebody changed it.
pub fn open_identity(root: &[u8; 32], sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    note::open(root, SEAL_INFO, sealed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nfs_pass::{open_pass, seal_pass};

    #[test]
    fn only_the_tenants_root_says_who_it_was() {
        let (root, tenant) = ([7; 32], [1; 16]);
        let sealed = seal_identity(&root, &tenant, b"alice").unwrap();
        assert_eq!(**open_identity(&root, &sealed).unwrap(), *b"alice");
        assert!(open_identity(&[8; 32], &sealed).is_err());
        // Whoever reads the audit log cannot log in with what is there.
        assert!(open_pass(&root, &sealed).is_err());
        let pass = seal_pass(&root, &tenant, b"alice").unwrap();
        assert!(open_identity(&root, &pass).is_err());
    }
}
