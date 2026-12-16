//! At-rest sealing of the key manager's Raft log (GH #109, ADR-007).
//!
//! The key group's log entries carry system master keys
//! (`KeyCommand::CreateEpoch`). ADR-007 requires the Raft log on disk to
//! be "encrypted with node-local key"; this sealer is that key, applied
//! to every record the fjall log store writes (entries, vote, committed
//! and purged markers alike) via [`kiseki_raft::RecordSealer`].
//!
//! The key is derived per node from the node's identity secret (HKDF,
//! [`derive_at_rest_key`]) with a salt naming this store and the node
//! id, so two members never share it and the store never shares a key
//! with the node's other at-rest uses.

use std::io;

use kiseki_crypto::aead::{Aead, GCM_NONCE_LEN};
use kiseki_raft::RecordSealer;
use zeroize::Zeroizing;

use crate::node_identity::{derive_at_rest_key, NodeIdentityError, NodeIdentitySource};

/// Domain separator in the HKDF salt, so this key differs from every
/// other key derived from the same node identity.
pub(crate) const SALT_DOMAIN: &[u8] = b"kiseki-keyserver/raft-log/v1/";

/// The tenant key group's domain (GH #332): its own at-rest key, so a
/// copy of one group's log does not open the other's.
pub(crate) const TENANT_SALT_DOMAIN: &[u8] = b"kiseki-keyserver/tenant-raft-log/v1/";

/// AES-256-GCM sealer keyed by a node-local key.
pub struct KeyLogSealer {
    key: Zeroizing<[u8; 32]>,
    aead: Aead,
}

impl KeyLogSealer {
    /// Derive the sealer for member `node_id` of the key group.
    ///
    /// # Errors
    /// The identity secret is unavailable or HKDF fails.
    pub fn for_node(
        identity: &dyn NodeIdentitySource,
        node_id: u64,
    ) -> Result<Self, NodeIdentityError> {
        Self::for_node_in(identity, node_id, SALT_DOMAIN)
    }

    /// As [`Self::for_node`], under another group's salt domain.
    pub(crate) fn for_node_in(
        identity: &dyn NodeIdentitySource,
        node_id: u64,
        domain: &[u8],
    ) -> Result<Self, NodeIdentityError> {
        let mut salt = domain.to_vec();
        salt.extend_from_slice(&node_id.to_be_bytes());
        Ok(Self {
            key: derive_at_rest_key(identity, &salt)?,
            aead: Aead::new(),
        })
    }
}

impl std::fmt::Debug for KeyLogSealer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyLogSealer").finish_non_exhaustive()
    }
}

fn sealing_failed<E: std::fmt::Display>(e: E) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("key log sealing: {e}"))
}

impl RecordSealer for KeyLogSealer {
    /// Output: `nonce (12) || ciphertext-with-tag`. The nonce is random
    /// per record (`Aead::seal`).
    fn seal(&self, aad: &[u8], plaintext: &[u8]) -> io::Result<Vec<u8>> {
        let (ct, nonce) = self
            .aead
            .seal(&self.key, plaintext, aad)
            .map_err(sealing_failed)?;
        let mut out = Vec::with_capacity(GCM_NONCE_LEN + ct.len());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    fn open(&self, aad: &[u8], sealed: &[u8]) -> io::Result<Vec<u8>> {
        if sealed.len() < GCM_NONCE_LEN {
            return Err(sealing_failed("record shorter than a nonce"));
        }
        let (nonce, ct) = sealed.split_at(GCM_NONCE_LEN);
        let mut nonce_bytes = [0u8; GCM_NONCE_LEN];
        nonce_bytes.copy_from_slice(nonce);
        self.aead
            .open(&self.key, &nonce_bytes, ct, aad)
            .map_err(sealing_failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_identity::TestIdentitySource;

    #[test]
    fn round_trips_and_binds_node_and_aad() {
        let id = TestIdentitySource::new(vec![7u8; 32]);
        let a = KeyLogSealer::for_node(&id, 1).unwrap();
        let b = KeyLogSealer::for_node(&id, 2).unwrap();
        let sealed = a.seal(b"raft_log\0\x01", b"master key").unwrap();
        assert!(!sealed.windows(10).any(|w| w == b"master key"));
        assert_eq!(a.open(b"raft_log\0\x01", &sealed).unwrap(), b"master key");
        assert!(a.open(b"raft_log\0\x02", &sealed).is_err(), "AAD not bound");
        assert!(
            b.open(b"raft_log\0\x01", &sealed).is_err(),
            "node key shared"
        );
    }
}
