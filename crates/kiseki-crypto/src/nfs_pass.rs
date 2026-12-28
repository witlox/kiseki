//! The pass in a client's own certificate by which it says over NFS who it is (ADR-059 D3).

use zeroize::Zeroizing;

use crate::error::CryptoError;
use crate::note;

/// Not that of a session token: neither can be used as the other.
const SEAL_INFO: &[u8] = b"kiseki/nfs-pass/seal/v1";

/// A pass that only `tenant`'s root opens, with `what` in it. `root` is that tenant's.
///
/// # Errors
/// There are no random bytes, or key derivation failed.
pub fn seal_pass(root: &[u8; 32], tenant: &[u8; 16], what: &[u8]) -> Result<Vec<u8>, CryptoError> {
    note::seal(root, SEAL_INFO, tenant, what)
}

/// The tenant that `pass` names, if it has the form of one. It says so itself: nothing holds
/// before [`open_pass`].
#[must_use]
pub fn pass_tenant(pass: &[u8]) -> Option<[u8; 16]> {
    note::tenant(pass)
}

/// What is in `pass`, if it was sealed for its tenant with `root`.
///
/// # Errors
/// It was not, or somebody changed it.
pub fn open_pass(root: &[u8; 32], pass: &[u8]) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    note::open(root, SEAL_INFO, pass)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::s3_session::{open_session, seal_session};

    const ROOT: [u8; 32] = [7; 32];
    const TENANT: [u8; 16] = [1; 16];

    #[test]
    fn only_the_tenants_root_opens_a_pass() {
        let pass = seal_pass(&ROOT, &TENANT, b"alice").unwrap();
        assert_eq!(pass_tenant(&pass), Some(TENANT));
        assert_eq!(**open_pass(&ROOT, &pass).unwrap(), *b"alice");
        assert!(open_pass(&[8; 32], &pass).is_err());
        for at in 0..pass.len() {
            let mut other = pass.clone();
            other[at] ^= 1;
            assert!(open_pass(&ROOT, &other).is_err(), "byte {at}");
        }
    }

    #[test]
    fn a_pass_is_no_session_token_and_the_other_way_round() {
        let pass = seal_pass(&ROOT, &TENANT, b"alice").unwrap();
        assert!(open_session(&ROOT, &pass).is_err());
        let token = seal_session(&ROOT, &TENANT, b"alice").unwrap();
        assert!(open_pass(&ROOT, &token).is_err());
    }
}
