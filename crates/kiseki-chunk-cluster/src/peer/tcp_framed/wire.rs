//! Wire-level message types for the fabric over TCP-framed-postcard.
//!
//! Why this exists: until 2026-06-01 the fabric (`FabricPeer`) ran
//! exclusively over tonic gRPC. The local 3-node loopback profile that
//! day measured `put_send.transport = 1 598 µs` per fragment vs ~115 µs
//! of actual receiver-side work — ~14× the receiver cost, all of it in
//! the gRPC/h2 stack. ADR-042 §2.2 introduced TCP-framed-postcard for
//! the gateway↔client edge for exactly this reason; the fabric edge
//! was overlooked. This module + its `client` / `server` siblings
//! close that gap.
//!
//! Wire layout reuses
//! [`kiseki_proto::native_contract::wire_tcp_framed`] unchanged — that
//! module's frame protocol is verb-agnostic. We only add the verb
//! catalogue (`FABRIC_VERB_*` consts) and the typed metadata + bulk
//! split for each verb.
//!
//! ## Verb catalogue
//!
//! | tag                  | request meta                                   | request bulk        | response meta             | response bulk      |
//! | -------------------- | ---------------------------------------------- | ------------------- | ------------------------- | ------------------ |
//! | `fb.put_fragment`    | [`PutFragmentMeta`]                            | `envelope.ciphertext` | [`PutFragmentResponse`] | (empty)            |
//! | `fb.get_fragment`    | [`GetFragmentMeta`]                            | (empty)             | [`GetFragmentResponseMeta`] | `envelope.ciphertext` |
//! | `fb.delete_fragment` | [`DeleteFragmentMeta`]                         | (empty)             | [`DeleteFragmentResponse`] | (empty)            |
//! | `fb.has_fragment`    | [`HasFragmentMeta`]                            | (empty)             | [`HasFragmentResponse`]   | (empty)            |
//!
//! `put_fragment` and `get_fragment` split the envelope's
//! `ciphertext` (the bulk Vec<u8>) onto the bulk lane — same V3
//! perf trick the gateway path already uses so we don't postcard-
//! encode/decode 64 KiB on every fragment.

use kiseki_chunk::{FragmentSet, StoredSet};
use kiseki_common::ids::{ChunkId, OrgId};
use kiseki_common::tenancy::KeyEpoch;
use serde::{Deserialize, Serialize};

use crate::peer::ResealStep;

/// Verb tag for `FabricPeer::put_fragment`.
pub const FABRIC_VERB_PUT_FRAGMENT: &str = "fb.put_fragment";
/// Verb tag for `FabricPeer::get_fragment`.
pub const FABRIC_VERB_GET_FRAGMENT: &str = "fb.get_fragment";
/// Verb tag for `FabricPeer::delete_fragment`.
pub const FABRIC_VERB_DELETE_FRAGMENT: &str = "fb.delete_fragment";
/// Verb tag for `FabricPeer::has_fragment`.
pub const FABRIC_VERB_HAS_FRAGMENT: &str = "fb.has_fragment";

/// Verb tag for `FabricPeer::reseal`.
pub const FABRIC_VERB_RESEAL: &str = "fb.reseal";

/// Envelope metadata MINUS the ciphertext bulk (V3-style split).
///
/// `ciphertext` rides on the wire's `bulk_bytes` lane — never inside
/// this postcard struct — so a 64 KiB fragment skips the postcard
/// serialize/deserialize memcopy on both sides. Reconstruct via
/// [`EnvelopeMeta::with_ciphertext`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvelopeMeta {
    /// 16-byte AES-GCM authentication tag.
    pub auth_tag: [u8; 16],
    /// 12-byte AES-GCM nonce (ADR-044 convergent).
    pub nonce: [u8; 12],
    /// System key epoch used for DEK derivation.
    pub system_epoch: KeyEpoch,
    /// Optional tenant key epoch (set when the envelope is wrapped).
    pub tenant_epoch: Option<KeyEpoch>,
    /// Tenant KEK wraps the system DEK derivation material.
    pub tenant_wrapped_material: Option<Vec<u8>>,
    /// Content-addressed chunk id (clear for dedup + routing).
    pub chunk_id: ChunkId,
}

impl EnvelopeMeta {
    /// Decompose [`kiseki_crypto::envelope::Envelope`] into (meta, ciphertext).
    /// Used by the client right before writing a `put_fragment` frame.
    #[must_use]
    pub fn split_from(env: kiseki_crypto::envelope::Envelope) -> (Self, Vec<u8>) {
        let kiseki_crypto::envelope::Envelope {
            ciphertext,
            auth_tag,
            nonce,
            system_epoch,
            tenant_epoch,
            tenant_wrapped_material,
            chunk_id,
        } = env;
        (
            Self {
                auth_tag,
                nonce,
                system_epoch,
                tenant_epoch,
                tenant_wrapped_material,
                chunk_id,
            },
            ciphertext,
        )
    }

    /// Reassemble an [`Envelope`] from this meta + the bulk ciphertext.
    /// Used by the server's `put_fragment` handler and the client's
    /// `get_fragment` response handler.
    #[must_use]
    pub fn with_ciphertext(self, ciphertext: Vec<u8>) -> kiseki_crypto::envelope::Envelope {
        kiseki_crypto::envelope::Envelope {
            ciphertext,
            auth_tag: self.auth_tag,
            nonce: self.nonce,
            system_epoch: self.system_epoch,
            tenant_epoch: self.tenant_epoch,
            tenant_wrapped_material: self.tenant_wrapped_material,
            chunk_id: self.chunk_id,
        }
    }
}

// -- put_fragment ----------------------------------------------------

/// `fb.put_fragment` request meta. The envelope's ciphertext rides on
/// the bulk lane, the other envelope fields are in [`Self::envelope`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutFragmentMeta {
    /// Chunk id (also embedded in [`EnvelopeMeta::chunk_id`]; carried
    /// here too for early routing/inspection before bulk read).
    pub chunk_id: ChunkId,
    /// EC fragment index, or [`kiseki_chunk::WHOLE_COPY`].
    pub fragment_index: u32,
    /// Tenant scope for placement.
    pub tenant_id: OrgId,
    /// Affinity pool / class hint (ADR-045). Empty string = default.
    pub pool_id: String,
    /// Envelope metadata MINUS the ciphertext.
    pub envelope: EnvelopeMeta,
}

/// `fb.put_fragment` response meta. Returned via `meta_bytes`; bulk empty.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutFragmentResponse {
    /// `true` if the receiver stored a fresh copy, `false` on dedup.
    pub stored: bool,
}

// -- get_fragment ----------------------------------------------------

/// `fb.get_fragment` request meta. No bulk; response carries the
/// envelope split across meta + bulk lanes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetFragmentMeta {
    /// Chunk id of the fragment to fetch.
    pub chunk_id: ChunkId,
    /// EC fragment index.
    pub fragment_index: u32,
    /// Of which set. `None`: the one with the newest key.
    pub set: Option<FragmentSet>,
}

/// `fb.get_fragment` response meta. Bulk = envelope ciphertext.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetFragmentResponseMeta {
    /// Envelope fields excluding the ciphertext (which is bulk).
    pub envelope: EnvelopeMeta,
}

// -- delete_fragment -------------------------------------------------

/// `fb.delete_fragment` request meta. Idempotent on the receiver.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteFragmentMeta {
    /// Chunk id of the fragment to delete.
    pub chunk_id: ChunkId,
    /// EC fragment index.
    pub fragment_index: u32,
    /// Tenant scope (mirrors the gRPC service's authn check).
    pub tenant_id: OrgId,
}

/// `fb.delete_fragment` response meta.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteFragmentResponse {
    /// `true` if the fragment was present and deleted, `false` if
    /// absent (still success — idempotent).
    pub deleted: bool,
}

// -- has_fragment ----------------------------------------------------

/// `fb.has_fragment` request meta. Used by the repair scrub.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HasFragmentMeta {
    /// Chunk id of the fragment to probe.
    pub chunk_id: ChunkId,
    /// EC fragment index.
    pub fragment_index: u32,
}

/// `fb.has_fragment` response meta.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HasFragmentResponse {
    /// The sets of which the peer has this `(chunk_id, fragment_index)`.
    pub sets: Vec<FragmentSet>,
    /// The epoch of each. A peer of an earlier version ends before them, and
    /// does not mind them.
    pub epochs: Vec<u64>,
}

impl HasFragmentResponse {
    /// What this node has.
    #[must_use]
    pub fn of(sets: &[StoredSet]) -> Self {
        Self {
            sets: sets.iter().map(|s| s.set).collect(),
            epochs: sets.iter().map(|s| s.epoch).collect(),
        }
    }

    /// What a peer has, by its answer.
    ///
    /// # Errors
    /// It is no answer.
    pub fn read(answer: &[u8]) -> Result<Vec<StoredSet>, postcard::Error> {
        let (sets, rest) = postcard::take_from_bytes::<Vec<FragmentSet>>(answer)?;
        let epochs: Vec<u64> = if rest.is_empty() {
            Vec::new()
        } else {
            postcard::from_bytes(rest)?
        };
        let epochs = epochs.into_iter().chain(std::iter::repeat(0));
        let sets = sets.into_iter().zip(epochs);
        Ok(sets.map(|(set, epoch)| StoredSet { epoch, set }).collect())
    }
}

// -- reseal ----------------------------------------------------------

/// `fb.reseal` request meta: a [`ResealStep`], with the ciphertext on the bulk
/// lane. The answer is a [`Resealed`](crate::peer::Resealed). New steps go to
/// the end.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResealMeta {
    /// [`ResealStep::SealsUnder`].
    SealsUnder,
    /// [`ResealStep::Keep`]: index, pool, part, digest.
    Keep(u32, String, EnvelopeMeta, [u8; 32]),
    /// [`ResealStep::DropOlder`]: chunk, index, what stays, up to which epoch.
    DropOlder(ChunkId, u32, FragmentSet, u64),
}

impl ResealMeta {
    /// The step, and what goes on the bulk lane.
    #[must_use]
    pub fn split_from(step: ResealStep) -> (Self, Vec<u8>) {
        match step {
            ResealStep::SealsUnder => (Self::SealsUnder, Vec::new()),
            ResealStep::Keep {
                index,
                pool,
                part,
                digest,
            } => {
                let (part, bytes) = EnvelopeMeta::split_from(part);
                (Self::Keep(index, pool, part, digest), bytes)
            }
            ResealStep::DropOlder {
                chunk_id,
                index,
                kept,
                up_to,
            } => (Self::DropOlder(chunk_id, index, kept, up_to), Vec::new()),
        }
    }

    /// The step again.
    #[must_use]
    pub fn with_bulk(self, bytes: Vec<u8>) -> ResealStep {
        match self {
            Self::SealsUnder => ResealStep::SealsUnder,
            Self::Keep(index, pool, part, digest) => ResealStep::Keep {
                index,
                pool,
                part: part.with_ciphertext(bytes),
                digest,
            },
            Self::DropOlder(chunk_id, index, kept, up_to) => ResealStep::DropOlder {
                chunk_id,
                index,
                kept,
                up_to,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nodes of two versions ask each other during an upgrade.
    #[test]
    fn an_answer_without_epochs_is_understood_and_so_is_one_with_them() {
        #[derive(Serialize, Deserialize)]
        struct Before {
            sets: Vec<FragmentSet>,
        }
        let sets = [(2, [1; 16]), (3, [2; 16])].map(|(epoch, set)| StoredSet { epoch, set });
        let now = postcard::to_allocvec(&HasFragmentResponse::of(&sets)).unwrap();
        assert_eq!(HasFragmentResponse::read(&now).unwrap(), sets);
        let read_before: Before = postcard::from_bytes(&now).unwrap();
        assert_eq!(read_before.sets, sets.map(|s| s.set));
        let before = postcard::to_allocvec(&read_before).unwrap();
        let read = HasFragmentResponse::read(&before).unwrap();
        assert_eq!(read, sets.map(|s| StoredSet { epoch: 0, ..s }));
    }

    #[test]
    fn envelope_meta_roundtrip() {
        let env = kiseki_crypto::envelope::Envelope {
            ciphertext: vec![0xab; 100],
            auth_tag: [0x42; 16],
            nonce: [0x33; 12],
            system_epoch: KeyEpoch(7),
            tenant_epoch: Some(KeyEpoch(3)),
            tenant_wrapped_material: Some(vec![0xcd; 40]),
            chunk_id: ChunkId([0x99; 32]),
        };
        let (meta, ct) = EnvelopeMeta::split_from(env.clone());
        let reconstructed = meta.with_ciphertext(ct);
        assert_eq!(env, reconstructed);
    }

    #[test]
    fn put_fragment_meta_postcard_roundtrip() {
        let meta = PutFragmentMeta {
            chunk_id: ChunkId([0x11; 32]),
            fragment_index: 3,
            tenant_id: OrgId(uuid::Uuid::from_u128(1)),
            pool_id: "fast-nvme".into(),
            envelope: EnvelopeMeta {
                auth_tag: [0; 16],
                nonce: [0; 12],
                system_epoch: KeyEpoch(1),
                tenant_epoch: None,
                tenant_wrapped_material: None,
                chunk_id: ChunkId([0x11; 32]),
            },
        };
        let bytes = postcard::to_allocvec(&meta).unwrap();
        let decoded: PutFragmentMeta = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(meta, decoded);
    }
}
