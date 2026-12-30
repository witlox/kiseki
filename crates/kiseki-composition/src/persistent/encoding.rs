//! On-disk record encoding shared by every `CompositionStorage`
//! backend. Lives outside any specific backend module so the wire
//! format is the single source of truth — swapping backends does not
//! re-serialize rows.
//!
//! Schema version bumps go through ADR-040 §D8.

use kiseki_common::ids::{CompositionId, NamespaceId, SequenceNumber};

use super::error::PersistentStoreError;
use crate::composition::Composition;
use crate::naming::NameToken;

/// Current on-disk schema version. Bumped on incompatible changes.
/// 2 = `content_type` is sealed (I-L7). 3 = the row says what it is (`node`).
/// 4 = the row has the `hashed_key` of its Create. 6 = it has a rights list.
/// 7 = it says whether it was replaced.
pub const COMPOSITION_RECORD_SCHEMA_VERSION: u8 = 7;

// -- Composition record (`comps` partition) ---------------------------

/// `[1 byte: version][postcard payload]` — ADR-040 §D2 layout.
pub fn encode_composition(comp: &Composition) -> Result<Vec<u8>, PersistentStoreError> {
    let mut out = Vec::with_capacity(280);
    out.push(COMPOSITION_RECORD_SCHEMA_VERSION);
    let payload = postcard::to_stdvec(comp)?;
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Inverse of [`encode_composition`]. Rejects every other
/// `schema_version`: an older record carries a plaintext `content_type`
/// this binary would take for a sealed one.
pub fn decode_composition(bytes: &[u8]) -> Result<Composition, PersistentStoreError> {
    let Some((&version, payload)) = bytes.split_first() else {
        return Err(PersistentStoreError::Decode("empty record".to_owned()));
    };
    if version > COMPOSITION_RECORD_SCHEMA_VERSION {
        return Err(PersistentStoreError::SchemaTooNew {
            found: version,
            supported: COMPOSITION_RECORD_SCHEMA_VERSION,
        });
    }
    if version < COMPOSITION_RECORD_SCHEMA_VERSION {
        return Err(PersistentStoreError::Decode(format!(
            "record version {version} is older than {COMPOSITION_RECORD_SCHEMA_VERSION}"
        )));
    }
    Ok(postcard::from_bytes(payload)?)
}

// -- Name index (`names` / `names_rev` partitions, I-L7) ---------------

/// A name's key: 16 bytes `ns_id` || 32-byte token. The fixed namespace
/// prefix gives a per-namespace range scan in any LSM / B-tree backend.
#[must_use]
pub fn name_key(ns: NamespaceId, token: &NameToken) -> Vec<u8> {
    let mut out = Vec::with_capacity(48);
    out.extend_from_slice(ns.0.as_bytes());
    out.extend_from_slice(&token.0);
    out
}

/// Inverse of [`name_key`]; also the `names_rev` value.
pub fn decode_name_key(bytes: &[u8]) -> Result<(NamespaceId, NameToken), PersistentStoreError> {
    let (Some((ns, rest)), true) = (bytes.split_first_chunk::<16>(), bytes.len() == 48) else {
        return Err(PersistentStoreError::Decode(format!(
            "name key has wrong length: {}",
            bytes.len()
        )));
    };
    let mut token = [0u8; 32];
    token.copy_from_slice(rest);
    Ok((NamespaceId(uuid::Uuid::from_bytes(*ns)), NameToken(token)))
}

/// A `names` value: who has the name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NameRow {
    /// The object the name leads to.
    pub id: CompositionId,
    /// The file it is a version of, called after its first object.
    pub file: CompositionId,
    /// The name, sealed.
    pub sealed: Vec<u8>,
}

/// 16-byte composition id || 16-byte file || sealed name.
#[must_use]
pub fn encode_name_row(row: &NameRow) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 + row.sealed.len());
    out.extend_from_slice(row.id.0.as_bytes());
    out.extend_from_slice(row.file.0.as_bytes());
    out.extend_from_slice(&row.sealed);
    out
}

/// Inverse of [`encode_name_row`]. The only reader of a `names` value.
pub fn decode_name_row(bytes: &[u8]) -> Result<NameRow, PersistentStoreError> {
    let too_short = || PersistentStoreError::Decode(format!("name row too short: {}", bytes.len()));
    let (id, rest) = bytes.split_first_chunk::<16>().ok_or_else(too_short)?;
    let (file, sealed) = rest.split_first_chunk::<16>().ok_or_else(too_short)?;
    Ok(NameRow {
        id: CompositionId(uuid::Uuid::from_bytes(*id)),
        file: CompositionId(uuid::Uuid::from_bytes(*file)),
        sealed: sealed.to_vec(),
    })
}

// -- Stuck-state meta value -------------------------------------------

/// Empty bytes = `None` (not stuck). 12 bytes = `Some((seq u64 LE,
/// retries u32 LE))`. Any other length is malformed.
#[must_use]
pub fn encode_stuck_state(state: Option<(SequenceNumber, u32)>) -> Vec<u8> {
    match state {
        None => Vec::new(),
        Some((seq, retries)) => {
            let mut out = Vec::with_capacity(12);
            out.extend_from_slice(&seq.0.to_le_bytes());
            out.extend_from_slice(&retries.to_le_bytes());
            out
        }
    }
}

/// Inverse of [`encode_stuck_state`]. Returns the malformed-length
/// case as `Decode` so the metric label matches the schema-mismatch
/// taxonomy.
pub fn decode_stuck_state(
    bytes: &[u8],
) -> Result<Option<(SequenceNumber, u32)>, PersistentStoreError> {
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.len() != 12 {
        return Err(PersistentStoreError::Decode(format!(
            "stuck_state has wrong length: {}",
            bytes.len()
        )));
    }
    let mut seq_bytes = [0u8; 8];
    seq_bytes.copy_from_slice(&bytes[0..8]);
    let mut retry_bytes = [0u8; 4];
    retry_bytes.copy_from_slice(&bytes[8..12]);
    Ok(Some((
        SequenceNumber(u64::from_le_bytes(seq_bytes)),
        u32::from_le_bytes(retry_bytes),
    )))
}
