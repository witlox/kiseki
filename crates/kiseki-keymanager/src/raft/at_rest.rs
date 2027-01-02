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
//!
//! The secrets in an entry are sealed apart from the rest, under a key that also needs their
//! owner's slot ([`super::slots`]). So they can be destroyed while the log stays.

use std::io;
use std::path::Path;
use std::sync::Arc;

use kiseki_crypto::aead::{Aead, GCM_NONCE_LEN};
use kiseki_raft::RecordSealer;
use zeroize::Zeroizing;

use openraft::{EntryPayload, RaftTypeConfig};
use serde::{Deserialize, Serialize};

use super::slots::{Owner, Slots};
use super::types::KeyTypeConfig;
use crate::node_identity::{derive_at_rest_key, NodeIdentitySource};

type Entry = <KeyTypeConfig as RaftTypeConfig>::Entry;

/// Domain separator in the HKDF salt, so this key differs from every
/// other key derived from the same node identity.
pub(crate) const SALT_DOMAIN: &[u8] = b"kiseki-keyserver/raft-log/v2/";

/// The tenant key group's domain (GH #332): its own at-rest key, so a
/// copy of one group's log does not open the other's.
pub(crate) const TENANT_SALT_DOMAIN: &[u8] = b"kiseki-keyserver/tenant-raft-log/v2/";

/// AES-256-GCM sealer keyed by a node-local key.
pub struct KeyLogSealer {
    key: Zeroizing<[u8; 32]>,
    aead: Aead,
    slots: Arc<Slots>,
}

/// What is sealed under the node's key.
#[derive(Serialize, Deserialize)]
struct Kept {
    /// The record. If it is an entry with secrets they are empty here.
    record: Vec<u8>,
    /// The secrets, sealed under their owner's key as well.
    apart: Option<Vec<u8>>,
}

/// The start of the additional data of a log entry, as `kiseki_raft` makes it.
const OF_AN_ENTRY: &[u8] = b"raft_log\0";

/// The entry in a `record`, if it can have secrets. Before it is the version of the encoding.
fn entry_in(aad: &[u8], record: &[u8]) -> io::Result<Option<Entry>> {
    if !aad.starts_with(OF_AN_ENTRY) {
        return Ok(None);
    }
    let entry = record.get(1..).unwrap_or_default();
    postcard::from_bytes(entry)
        .map(Some)
        .map_err(sealing_failed)
}

/// The secrets in an entry, and whose they are.
fn secrets_in(entry: &mut Entry) -> Option<(Owner, Vec<&mut Vec<u8>>)> {
    match &mut entry.payload {
        EntryPayload::Normal(command) => command.secrets(),
        EntryPayload::Blank | EntryPayload::Membership(_) => None,
    }
}

/// `record` with `entry` in it.
fn with_entry(record: &[u8], entry: &Entry) -> io::Result<Vec<u8>> {
    let mut out = record[..1].to_vec();
    out.extend(postcard::to_stdvec(entry).map_err(sealing_failed)?);
    Ok(out)
}

/// The secrets of one owner belong to that owner and to one record.
fn apart_aad(aad: &[u8]) -> Vec<u8> {
    [b"secrets/".as_slice(), aad].concat()
}

impl KeyLogSealer {
    /// Derive the sealer for member `node_id` of the key group.
    ///
    /// # Errors
    /// The identity secret is unavailable, HKDF fails, or `slots` cannot be made.
    pub(crate) fn for_node_in(
        identity: &dyn NodeIdentitySource,
        node_id: u64,
        domain: &[u8],
        slots: &Path,
    ) -> io::Result<Self> {
        let mut salt = domain.to_vec();
        salt.extend_from_slice(&node_id.to_be_bytes());
        let key = derive_at_rest_key(identity, &salt).map_err(io::Error::other)?;
        Ok(Self {
            slots: Arc::new(Slots::open(slots, key.clone())?),
            key,
            aead: Aead::new(),
        })
    }

    /// The slots of the owners of the secrets.
    pub(crate) fn slots(&self) -> Arc<Slots> {
        Arc::clone(&self.slots)
    }

    /// `nonce (12) || ciphertext-with-tag`. The nonce is random per record (`Aead::seal`).
    fn seal_under(&self, key: &Zeroizing<[u8; 32]>, aad: &[u8], of: &[u8]) -> io::Result<Vec<u8>> {
        let (ct, nonce) = self.aead.seal(key, of, aad).map_err(sealing_failed)?;
        let mut out = Vec::with_capacity(GCM_NONCE_LEN + ct.len());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    fn open_under(
        &self,
        key: &Zeroizing<[u8; 32]>,
        aad: &[u8],
        sealed: &[u8],
    ) -> io::Result<Vec<u8>> {
        let Some((nonce, ct)) = sealed.split_first_chunk::<GCM_NONCE_LEN>() else {
            return Err(sealing_failed("record shorter than a nonce"));
        };
        let opened = self.aead.open(key, nonce, ct, aad);
        opened.map_err(sealing_failed)
    }

    /// Takes the secrets out of an entry and seals them apart. None are kept of an owner whose
    /// slot is erased.
    fn take_apart(&self, aad: &[u8], record: &[u8]) -> io::Result<Option<Kept>> {
        let Some(mut entry) = entry_in(aad, record)? else {
            return Ok(None);
        };
        let Some((owner, secrets)) = secrets_in(&mut entry) else {
            return Ok(None);
        };
        if secrets.iter().all(|secret| secret.is_empty()) {
            return Ok(None);
        }
        let taken = secrets.into_iter().map(std::mem::take).map(Zeroizing::new);
        let taken: Vec<Zeroizing<Vec<u8>>> = taken.collect();
        let apart = match self.slots.to_seal(owner)? {
            Some(key) => {
                let all: Vec<&[u8]> = taken.iter().map(|secret| secret.as_slice()).collect();
                let all = Zeroizing::new(postcard::to_stdvec(&all).map_err(sealing_failed)?);
                Some(self.seal_under(&key, &apart_aad(aad), &all)?)
            }
            None => None,
        };
        let record = with_entry(record, &entry)?;
        Ok(Some(Kept { record, apart }))
    }

    /// The record with its secrets back in it, or as it is if they are gone.
    fn put_together(&self, aad: &[u8], kept: Kept) -> io::Result<Vec<u8>> {
        let Kept { record, apart } = kept;
        let Some(apart) = apart else {
            return Ok(record);
        };
        let Some(mut entry) = entry_in(aad, &record)? else {
            return Err(sealing_failed("secrets beside a record that has none"));
        };
        let Some((owner, places)) = secrets_in(&mut entry) else {
            return Err(sealing_failed("secrets beside an entry that has none"));
        };
        let Some(key) = self.slots.to_open(owner)? else {
            return Ok(record);
        };
        let Ok(all) = self.open_under(&key, &apart_aad(aad), &apart) else {
            // Of another slot than the one that there is.
            return self.slots.is_damaged(owner).map(|()| record);
        };
        let all = Zeroizing::new(all);
        let all: Vec<Vec<u8>> = postcard::from_bytes(&all).map_err(sealing_failed)?;
        if all.len() != places.len() {
            return Err(sealing_failed("other secrets than the entry has"));
        }
        for (place, secret) in places.into_iter().zip(all) {
            *place = secret;
        }
        with_entry(&record, &entry)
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
    fn seal(&self, aad: &[u8], plaintext: &[u8]) -> io::Result<Vec<u8>> {
        let kept = self.take_apart(aad, plaintext)?.unwrap_or_else(|| Kept {
            record: plaintext.to_vec(),
            apart: None,
        });
        let kept = postcard::to_stdvec(&kept).map_err(sealing_failed)?;
        self.seal_under(&self.key, aad, &kept)
    }

    fn open(&self, aad: &[u8], sealed: &[u8]) -> io::Result<Vec<u8>> {
        let kept = self.open_under(&self.key, aad, sealed)?;
        self.put_together(aad, postcard::from_bytes(&kept).map_err(sealing_failed)?)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::node_identity::TestIdentitySource;
    use crate::raft_store::KeyCommand;

    const AAD: &[u8] = b"raft_log\0\x01";

    fn sealer(node: u64, dir: &Path) -> KeyLogSealer {
        let identity = TestIdentitySource::new(vec![7u8; 32]);
        KeyLogSealer::for_node_in(&identity, node, SALT_DOMAIN, dir).unwrap()
    }

    /// As the log's store writes `command`.
    fn record(command: KeyCommand) -> Vec<u8> {
        let log_id = openraft::testing::log_id::<KeyTypeConfig>(1, 1, 5);
        let payload = EntryPayload::Normal(command);
        let entry = postcard::to_stdvec(&Entry { log_id, payload }).unwrap();
        [&[1], entry.as_slice()].concat()
    }

    fn command(record: &[u8]) -> KeyCommand {
        match entry_in(AAD, record).unwrap().unwrap().payload {
            EntryPayload::Normal(command) => command,
            other => panic!("{other}"),
        }
    }

    fn tenant(n: u128) -> KeyCommand {
        KeyCommand::CreateTenant {
            tenant: uuid::Uuid::from_u128(n),
            kek: vec![0xAB; 32],
            wrapped_root: vec![0xCD; 60],
        }
    }

    fn secrets(mut of: KeyCommand) -> Vec<Vec<u8>> {
        let (_, secrets) = of.secrets().unwrap();
        secrets.into_iter().map(|secret| secret.clone()).collect()
    }

    #[test]
    fn round_trips_and_binds_node_and_aad() {
        let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (sealer(1, one.path()), sealer(2, two.path()));
        for (aad, plain) in [
            (AAD, record(tenant(1))),
            (AAD, record(KeyCommand::RotateToEpoch { epoch: 3 })),
            (b"raft_meta\0vote", b"\x01whatever".to_vec()),
        ] {
            let sealed = a.seal(aad, &plain).unwrap();
            assert!(!sealed
                .windows(8)
                .any(|w| w == [0xAB; 8] || w == b"whatever"));
            assert_eq!(a.open(aad, &sealed).unwrap(), plain);
            a.open(b"raft_log\0\x02", &sealed).unwrap_err();
            b.open(aad, &sealed).unwrap_err();
        }
    }

    /// ADR-003, "Destroying the key": with the slot the secrets of its owner are gone from the
    /// log, and only those.
    #[test]
    fn an_entry_loses_its_secrets_with_the_slot() {
        let dir = tempfile::tempdir().unwrap();
        let member = sealer(1, dir.path());
        let sealed = [1, 2].map(|n| member.seal(AAD, &record(tenant(n))).unwrap());
        // Not even who has the node's key finds them without the slot.
        let inner = member.open_under(&member.key, AAD, &sealed[0]).unwrap();
        assert!(!inner.windows(8).any(|w| w == [0xAB; 8] || w == [0xCD; 8]));

        let gone = Owner::Tenant(uuid::Uuid::from_u128(1));
        member.slots().erase(gone).unwrap();
        let read = |sealed| command(&member.open(AAD, sealed).unwrap());
        assert_eq!(secrets(read(&sealed[0])), vec![Vec::<u8>::new(); 2]);
        assert_eq!(read(&sealed[0]).to_string(), tenant(1).to_string());
        assert_eq!(secrets(read(&sealed[1])), secrets(tenant(2)));
        // One that comes later is kept without them, with or without them in it.
        let late = member.seal(AAD, &record(tenant(1))).unwrap();
        let inner = member.open_under(&member.key, AAD, &late).unwrap();
        assert!(!inner.windows(8).any(|w| w == [0xAB; 8]));
        let stripped = member.open(AAD, &late).unwrap();
        assert_eq!(secrets(command(&stripped)), vec![Vec::<u8>::new(); 2]);
        let again = member.seal(AAD, &stripped).unwrap();
        assert_eq!(member.open(AAD, &again).unwrap(), stripped);
    }

    /// A key that came with a rotation goes as the first one does.
    #[test]
    fn a_rotated_key_goes_with_the_slot_too() {
        let dir = tempfile::tempdir().unwrap();
        let member = sealer(1, dir.path());
        let tenant = uuid::Uuid::from_u128(1);
        let rotated = record(KeyCommand::RotateTenantKek {
            tenant,
            epoch: 2,
            kek: vec![0xAB; 32],
            wrapped_root: vec![0xCD; 60],
        });
        let is_in = |text: &[u8]| text.windows(8).any(|w| w == [0xAB; 8] || w == [0xCD; 8]);
        let sealed = member.seal(AAD, &rotated).unwrap();
        assert_eq!(member.open(AAD, &sealed).unwrap(), rotated);
        let inner = member.open_under(&member.key, AAD, &sealed).unwrap();
        assert!(!is_in(&inner), "it opens with the node's key alone");

        member.slots().erase(Owner::Tenant(tenant)).unwrap();
        let read = member.open(AAD, &sealed).unwrap();
        assert!(!is_in(&read));
        assert_eq!(secrets(command(&read)), vec![Vec::<u8>::new(); 2]);
    }

    /// Another slot in the place of the one that was there does not make a shred.
    #[test]
    fn secrets_of_a_slot_that_was_lost_are_missed() {
        let dir = tempfile::tempdir().unwrap();
        let sealed = sealer(1, dir.path()).seal(AAD, &record(tenant(1))).unwrap();
        for file in std::fs::read_dir(dir.path()).unwrap() {
            std::fs::remove_file(file.unwrap().path()).unwrap();
        }
        let member = sealer(1, dir.path());
        let owner = Owner::Tenant(uuid::Uuid::from_u128(1));
        member.slots().to_seal(owner).unwrap().unwrap();
        let read = command(&member.open(AAD, &sealed).unwrap());
        assert_eq!(secrets(read), vec![Vec::<u8>::new(); 2]);
        member.slots().has_read(&[]).unwrap_err();
        member.open(AAD, &sealed).unwrap_err();
    }
}
