//! Composition types and operations.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;

use kiseki_common::ids::{
    ChunkId, ChunkRef, CompositionId, NamespaceId, OrgId, SequenceNumber, ShardId,
};
use kiseki_common::rights::Requester;
use kiseki_log::intent::{PerspectiveSeq, WriteIntent};
use kiseki_log::traits::LogOps;
use lru::LruCache;

use crate::error::CompositionError;
use crate::multipart::{MultipartPart, MultipartState, MultipartUpload, SentCompletion};
use crate::namespace::Namespace;
use crate::naming::{NameKey, NameToken, SealedAttribute, SealedName};
use crate::node::{NamedChange, Node, NodeCreate};
use crate::rights::RightsNote;
use crate::room::{Room, Rooms};

/// Default inline data threshold in bytes. Data below this size is
/// stored inline in the delta payload rather than as a separate chunk.
pub const INLINE_DATA_THRESHOLD: u64 = 4096;

// Composition delta payloads (Phase 16f / 17 item 1).
//
// Each operation uses its own fixed-size payload format. The discriminator
// is the delta header's `operation` field (already present, already
// decoded by the hydrator), so the payload layouts don't need a leading
// op byte. Decoders return `None` when the wire shape does not parse —
// the hydrator treats that as a permanent skip so a malformed delta
// doesn't wedge the loop.

/// Wire size of the fixed prefix of the **Create** payload (40 bytes).
///
/// Layout (little-endian where applicable):
///   `[0..16)`  `composition_id` UUID
///   `[16..32)` `namespace_id` UUID
///   `[32..40)` `bytes_written` (u64 LE)
///
/// The Create payload always continues past this prefix with a
/// length-prefixed name + lens + perspective-seq tail; see
/// [`encode_composition_create_payload`] for the full shape.
pub const COMPOSITION_CREATE_PAYLOAD_PREFIX_LEN: usize = 40;

/// Wire size of the **Update** payload (24 bytes).
///
/// Layout (little-endian where applicable):
///   `[0..16)` `composition_id` UUID
///   `[16..24)` `bytes_written` (u64 LE)
///
/// `namespace_id` isn't carried because Update doesn't move a
/// composition between namespaces (rename is its own op). New chunks
/// ride in the delta header's `chunk_refs` field, same as Create.
pub const COMPOSITION_UPDATE_PAYLOAD_LEN: usize = 24;

/// Wire size of the **Delete** payload (16 bytes).
///
/// Layout: `[0..16)` `composition_id` UUID. No other fields needed —
/// the follower's local store has the rest already.
pub const COMPOSITION_DELETE_PAYLOAD_LEN: usize = 16;

/// Wire size of the **`NamespaceCreate`** payload (49 bytes).
///
/// ADR-040 Phase 18 — closes the namespace-replication hop.
///
/// Layout:
///   `[0..16)`  `namespace_id` UUID
///   `[16..32)` `tenant_id` (`OrgId`) UUID
///   `[32..48)` `shard_id` UUID
///   `[48]`     flags byte:
///                 bit 0 = `read_only`
///                 bit 1 = `versioning_enabled`
///                 bits 2-7 reserved (must be 0 for v1)
///
/// `compliance_tags` is intentionally not in this payload — operators
/// who need namespace-scoped compliance tags should configure them
/// via the control plane after the namespace is registered. A future
/// v2 payload can extend the wire with a length-prefixed tag array
/// using the same length-based dispatch as Create's optional name.
pub const NAMESPACE_CREATE_PAYLOAD_LEN: usize = 49;

/// Encode a `NamespaceCreate` delta payload.
#[must_use]
pub fn encode_namespace_create_payload(ns: &crate::namespace::Namespace) -> Vec<u8> {
    let mut out = Vec::with_capacity(NAMESPACE_CREATE_PAYLOAD_LEN);
    out.extend_from_slice(ns.id.0.as_bytes());
    out.extend_from_slice(ns.tenant_id.0.as_bytes());
    out.extend_from_slice(ns.shard_id.0.as_bytes());
    let mut flags = 0u8;
    if ns.read_only {
        flags |= 0b0000_0001;
    }
    if ns.versioning_enabled {
        flags |= 0b0000_0010;
    }
    out.push(flags);
    // ADR-045 §D3 tier policy, appended after the fixed prefix:
    // [count:1]{ [name_len:1][name utf8][quota_bytes:8 LE] }*.
    // A 49-byte payload (no appended section) decodes to an empty
    // policy, so pre-tier records stay readable.
    #[allow(clippy::cast_possible_truncation)] // tier count/name len bounded by CLI parsing
    {
        out.push(ns.tier_policy.len() as u8);
        for t in &ns.tier_policy {
            out.push(t.tier.len() as u8);
            out.extend_from_slice(t.tier.as_bytes());
            out.extend_from_slice(&t.quota_bytes.to_le_bytes());
        }
    }
    // ADR-024 2026-05-31 amendment §"three-tier durability" — append
    // the per-namespace size-band pool selector after the tier policy.
    // Wire shape:
    //   [bands_flag:1]   bits: 0=inline, 1=replicated, 2=ec
    //   for each set bit, in band order:
    //     [name_len:1][name utf8]
    // A truncated payload (no bands section) decodes to empty
    // `size_band_pools`, so namespaces created before the amendment
    // still round-trip cleanly.
    #[allow(clippy::cast_possible_truncation)] // name len bounded by CLI parsing (admin input)
    {
        let mut bands_flag: u8 = 0;
        if ns.size_band_pools.inline.is_some() {
            bands_flag |= 0b0000_0001;
        }
        if ns.size_band_pools.replicated.is_some() {
            bands_flag |= 0b0000_0010;
        }
        if ns.size_band_pools.ec.is_some() {
            bands_flag |= 0b0000_0100;
        }
        out.push(bands_flag);
        for band in [
            ns.size_band_pools.inline.as_deref(),
            ns.size_band_pools.replicated.as_deref(),
            ns.size_band_pools.ec.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            out.push(band.len() as u8);
            out.extend_from_slice(band.as_bytes());
        }
    }
    out
}

/// ADR-048 — encode a `MigrateChunkLocations` delta payload.
///
/// Wire layout:
/// ```text
/// [comp_id          : 16]  composition UUID
/// [pool_name_len u8 : 1 ]
/// [pool_name utf8   : N ]
/// [slab_id          : 16]  shared across every migrated chunk
/// [entry_count u32 LE: 4 ]
///   per entry:
///     [chunk_idx u32 LE    : 4 ]
///     [offset_in_slab u64 LE: 8 ]
///     [length u32 LE       : 4 ]
/// ```
/// All migrated chunks in one payload share the same destination
/// `pool_name + slab_id` — the compactor flushes one slab at a time,
/// so this is the natural batch. A composition that has chunks
/// landing in different slabs gets one delta per slab.
#[must_use]
pub fn encode_migrate_chunk_locations_payload(
    comp_id: CompositionId,
    pool_name: &str,
    slab_id: kiseki_common::SlabId,
    entries: &[(u32, u64, u32)], // (chunk_idx, offset_in_slab, length)
) -> Vec<u8> {
    let name_bytes = pool_name.as_bytes();
    let cap = 16 + 1 + name_bytes.len() + 16 + 4 + entries.len() * 16;
    let mut out = Vec::with_capacity(cap);
    out.extend_from_slice(comp_id.0.as_bytes());
    #[allow(clippy::cast_possible_truncation)] // pool names bounded by admin CLI parsing
    out.push(name_bytes.len() as u8);
    out.extend_from_slice(name_bytes);
    out.extend_from_slice(slab_id.0.as_bytes());
    #[allow(clippy::cast_possible_truncation)]
    // entry counts bounded by per-slab cap (≤ DEFAULT_SLAB_MAX_CHUNKS)
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (idx, off, len) in entries {
        out.extend_from_slice(&idx.to_le_bytes());
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
    }
    out
}

/// ADR-048 — decoded `MigrateChunkLocations` payload returned by
/// [`decode_migrate_chunk_locations_payload`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedMigrateChunkLocations {
    /// Target composition.
    pub composition_id: CompositionId,
    /// Pool that owns the slab.
    pub pool_name: String,
    /// Slab the migrated chunks now live in.
    pub slab_id: kiseki_common::SlabId,
    /// `(chunk_idx, offset_in_slab, length)` per migrated entry. The
    /// hydrator uses these to overwrite the corresponding entries in
    /// `Composition.chunk_locations`.
    pub entries: Vec<(u32, u64, u32)>,
}

/// Decode a `MigrateChunkLocations` payload. Returns `None` on a
/// truncated or malformed payload — the apply path treats the delta
/// as a no-op rather than crashing the state machine (defense in
/// depth; the encoder shouldn't ever emit a malformed payload, but
/// the hydrator is one of the few places where a corrupt delta
/// reaches user-visible state).
#[must_use]
pub fn decode_migrate_chunk_locations_payload(
    payload: &[u8],
) -> Option<DecodedMigrateChunkLocations> {
    if payload.len() < 16 + 1 {
        return None;
    }
    let comp_uuid = uuid::Uuid::from_slice(&payload[0..16]).ok()?;
    let name_len = payload[16] as usize;
    let mut pos = 17;
    let name_end = pos + name_len;
    if name_end + 16 + 4 > payload.len() {
        return None;
    }
    let pool_name = std::str::from_utf8(&payload[pos..name_end])
        .ok()?
        .to_owned();
    pos = name_end;
    let slab_uuid = uuid::Uuid::from_slice(&payload[pos..pos + 16]).ok()?;
    pos += 16;
    let count = u32::from_le_bytes(payload[pos..pos + 4].try_into().ok()?) as usize;
    pos += 4;
    if pos + count * 16 > payload.len() {
        return None;
    }
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let idx = u32::from_le_bytes(payload[pos..pos + 4].try_into().ok()?);
        pos += 4;
        let off = u64::from_le_bytes(payload[pos..pos + 8].try_into().ok()?);
        pos += 8;
        let len = u32::from_le_bytes(payload[pos..pos + 4].try_into().ok()?);
        pos += 4;
        entries.push((idx, off, len));
    }
    Some(DecodedMigrateChunkLocations {
        composition_id: CompositionId(comp_uuid),
        pool_name,
        slab_id: kiseki_common::SlabId(slab_uuid),
        entries,
    })
}

/// Decode a `NamespaceCreate` delta payload. Returns `None` if the
/// length doesn't match [`NAMESPACE_CREATE_PAYLOAD_LEN`] or any UUID
/// fails to parse. `compliance_tags` is always empty in v1.
#[must_use]
pub fn decode_namespace_create_payload(payload: &[u8]) -> Option<crate::namespace::Namespace> {
    // The fixed prefix is exactly NAMESPACE_CREATE_PAYLOAD_LEN; anything
    // beyond it is the ADR-045 tier-policy section (optional).
    if payload.len() < NAMESPACE_CREATE_PAYLOAD_LEN {
        return None;
    }
    let ns_uuid = uuid::Uuid::from_slice(&payload[0..16]).ok()?;
    let tenant_uuid = uuid::Uuid::from_slice(&payload[16..32]).ok()?;
    let shard_uuid = uuid::Uuid::from_slice(&payload[32..48]).ok()?;
    let flags = payload[48];

    // Parse the appended tier policy, if present. Malformed/truncated
    // trailing bytes degrade to an empty policy rather than failing the
    // whole decode (a namespace without a policy is valid).
    let mut tier_policy = Vec::new();
    let mut pos = NAMESPACE_CREATE_PAYLOAD_LEN;
    if let Some(&count) = payload.get(pos) {
        pos += 1;
        for _ in 0..count {
            let Some(&name_len) = payload.get(pos) else {
                break;
            };
            pos += 1;
            let name_end = pos + name_len as usize;
            let quota_end = name_end + 8;
            if quota_end > payload.len() {
                break;
            }
            let Ok(name) = std::str::from_utf8(&payload[pos..name_end]) else {
                break;
            };
            let mut q = [0u8; 8];
            q.copy_from_slice(&payload[name_end..quota_end]);
            tier_policy.push(crate::namespace::TierQuota {
                tier: name.to_owned(),
                quota_bytes: u64::from_le_bytes(q),
            });
            pos = quota_end;
        }
    }

    // Optional per-namespace size-band pool selector (ADR-024 amendment
    // 2026-05-31). Decoded best-effort — a truncated/malformed bands
    // section degrades to the default (empty) `NamespaceSizeBandPools`,
    // never failing the whole decode.
    let mut size_band_pools = crate::namespace::NamespaceSizeBandPools::default();
    if let Some(&bands_flag) = payload.get(pos) {
        pos += 1;
        for (bit, slot) in [
            (0b0000_0001u8, 0usize),
            (0b0000_0010u8, 1usize),
            (0b0000_0100u8, 2usize),
        ] {
            if bands_flag & bit == 0 {
                continue;
            }
            let Some(&name_len) = payload.get(pos) else {
                break;
            };
            pos += 1;
            let name_end = pos + name_len as usize;
            if name_end > payload.len() {
                break;
            }
            let Ok(name) = std::str::from_utf8(&payload[pos..name_end]) else {
                break;
            };
            let value = Some(name.to_owned());
            match slot {
                0 => size_band_pools.inline = value,
                1 => size_band_pools.replicated = value,
                _ => size_band_pools.ec = value,
            }
            pos = name_end;
        }
    }

    Some(crate::namespace::Namespace {
        id: NamespaceId(ns_uuid),
        tenant_id: kiseki_common::ids::OrgId(tenant_uuid),
        shard_id: kiseki_common::ids::ShardId(shard_uuid),
        read_only: flags & 0b0000_0001 != 0,
        versioning_enabled: flags & 0b0000_0010 != 0,
        compliance_tags: Vec::new(),
        tier_policy,
        size_band_pools,
        read_staleness_pref_ms: None,
    })
}

/// Decoded composition-create delta payload — see
/// [`decode_composition_create_payload`].
///
/// Tuple: `(comp_id, namespace_id, size, name, chunk_plaintext_lens,
/// perspective_seq, node, written_ms)`. `name` is `Some(_)` when the Create carried a
/// per-key binding (S3 / FUSE / NFS named PUT) and `None` for nameless
/// internal creates. `chunk_plaintext_lens` is `Some(_)` only for
/// multipart uploads (parts have arbitrary plaintext sizes); regular
/// PUTs leave it `None` and the read path uses the
/// `MAX_PLAINTEXT_PER_CHUNK` grid math. `perspective_seq` is `Some(_)`
/// when the async (decoupled-ack) producer minted an ingress HLC for
/// the per-name LWW guard, and `None` for sync surfaces. `node` is
/// `Some(_)` for what is not an S3 object. The last is when it was written,
/// in milliseconds since 1970.
pub type DecodedCompositionCreate = (
    CompositionId,
    NamespaceId,
    u64,
    Option<String>,
    Option<Vec<u32>>,
    Option<kiseki_log::intent::PerspectiveSeq>,
    Option<NodeCreate>,
    u64,
);

/// Encode a composition-create delta payload.
///
/// The wire shape is one fixed layout; there is no version dispatch.
/// Every field after the fixed 40-byte prefix is present, with
/// presence-bits / length-prefixes carrying the optional ones:
///
/// ```text
/// [comp_id              : 16]
/// [namespace_id         : 16]
/// [bytes_written u64 LE : 8 ]   <- fixed 40-byte prefix
/// [name_present u8      : 1 ]
///   if 1: [name_len u32 LE : 4][name utf8 : name_len]
/// [lens_count u32 LE    : 4 ]   <- 0 when no per-chunk lens carried
///   for each: [chunk_plaintext_len u32 LE : 4]
/// [written_ms u64 LE    : 8 ]   <- since 1970; the seq's, if there is one
/// [seq_present u8       : 1 ]
///   if 1: [logical u32 LE : 4][node_id u64 LE : 8]
/// [node                 : ... ] <- postcard; not there for an S3 object
/// [rights               : rest] <- a RightsNote; only behind a node
/// ```
///
/// `written_ms` is here because the log keeps no time of its own, and every
/// node has to say the same of an object.
///
/// `chunk_plaintext_lens` is currently set only by
/// `complete_multipart`: regular PUTs follow the
/// `MAX_PLAINTEXT_PER_CHUNK` grid and the read path uses index math,
/// so they pass `&[]` (encoded as `lens_count = 0`).
///
/// **Cross-surface seq contract (ADR-047 MF-9):** the synchronous
/// (POSIX / NFS / FUSE) gateway path passes `perspective_seq = None`
/// — the name-bind for that write is unconditional, Raft-commit-order
/// authoritative. The asynchronous (S3 / native decoupled-ack)
/// producer mints a `PerspectiveSeq` per write and passes
/// `Some(seq)`; the hydrator-side LWW guard then resolves concurrent
/// async same-name binds by `Some(seq) > Some(stored_seq)`. `None`
/// (sync) is treated as `-∞` for comparison so a sync-then-async
/// sequence lets the async write win (it has a real HLC timestamp);
/// an async-then-sync sequence lets the sync write win
/// (unconditional). See per-site doc comments on the four bind /
/// unbind sites for the full rule.
#[must_use]
pub fn encode_composition_create_payload(
    comp_id: CompositionId,
    namespace_id: NamespaceId,
    bytes_written: u64,
    name: Option<&str>,
    chunk_plaintext_lens: &[u32],
    perspective_seq: Option<kiseki_log::intent::PerspectiveSeq>,
) -> Vec<u8> {
    let name_bytes = name.map(str::as_bytes);
    let name_section_len = match name_bytes {
        Some(b) => 1 + 4 + b.len(),
        None => 1,
    };
    let lens_section_len = 4 + 4 * chunk_plaintext_lens.len();
    let seq_section_len = 8 + 1 + if perspective_seq.is_some() { 12 } else { 0 };
    let cap = COMPOSITION_CREATE_PAYLOAD_PREFIX_LEN
        + name_section_len
        + lens_section_len
        + seq_section_len;

    let mut out = Vec::with_capacity(cap);
    // Fixed prefix.
    out.extend_from_slice(comp_id.0.as_bytes());
    out.extend_from_slice(namespace_id.0.as_bytes());
    out.extend_from_slice(&bytes_written.to_le_bytes());
    // Name section.
    match name_bytes {
        Some(b) => {
            out.push(1);
            let name_len = u32::try_from(b.len()).unwrap_or(u32::MAX);
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(b);
        }
        None => out.push(0),
    }
    // Lens section.
    let lens_count = u32::try_from(chunk_plaintext_lens.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&lens_count.to_le_bytes());
    for &len in chunk_plaintext_lens {
        out.extend_from_slice(&len.to_le_bytes());
    }
    // Perspective-seq section.
    let written_ms = perspective_seq.map_or_else(crate::node::now_ms, |seq| seq.0.physical_ms);
    out.extend_from_slice(&written_ms.to_le_bytes());
    match perspective_seq {
        Some(seq) => {
            out.push(1);
            out.extend_from_slice(&seq.0.logical.to_le_bytes());
            out.extend_from_slice(&seq.0.node_id.0.to_le_bytes());
        }
        None => out.push(0),
    }
    out
}

/// Decode a composition-create delta payload.
///
/// Returns `None` on any structural mismatch — the hydrator treats
/// that as a permanent skip. The wire shape is the single layout
/// produced by [`encode_composition_create_payload`]; any other shape
/// is an error, not a recognised prior version.
#[must_use]
pub fn decode_composition_create_payload(payload: &[u8]) -> Option<DecodedCompositionCreate> {
    let (create, note) = decode_create(payload)?;
    crate::rights::RightsNote::read(note).ok().map(|_| create)
}

/// The same, and what is behind it: the bytes of a
/// [`crate::rights::RightsNote`].
pub(crate) fn decode_create(payload: &[u8]) -> Option<(DecodedCompositionCreate, &[u8])> {
    if payload.len() < COMPOSITION_CREATE_PAYLOAD_PREFIX_LEN {
        return None;
    }
    let comp_uuid = uuid::Uuid::from_slice(&payload[0..16]).ok()?;
    let ns_uuid = uuid::Uuid::from_slice(&payload[16..32]).ok()?;
    let mut size_bytes = [0u8; 8];
    size_bytes.copy_from_slice(&payload[32..40]);
    let size = u64::from_le_bytes(size_bytes);

    let mut pos = COMPOSITION_CREATE_PAYLOAD_PREFIX_LEN;

    // Name section.
    let name = {
        let present = *payload.get(pos)?;
        pos += 1;
        match present {
            0 => None,
            1 => {
                if payload.len() < pos + 4 {
                    return None;
                }
                let mut len_bytes = [0u8; 4];
                len_bytes.copy_from_slice(&payload[pos..pos + 4]);
                pos += 4;
                let name_len = u32::from_le_bytes(len_bytes) as usize;
                if payload.len() < pos + name_len {
                    return None;
                }
                let name = std::str::from_utf8(&payload[pos..pos + name_len])
                    .ok()?
                    .to_owned();
                pos += name_len;
                Some(name)
            }
            _ => return None,
        }
    };

    // Lens section.
    if payload.len() < pos + 4 {
        return None;
    }
    let mut count_bytes = [0u8; 4];
    count_bytes.copy_from_slice(&payload[pos..pos + 4]);
    pos += 4;
    let lens_count = u32::from_le_bytes(count_bytes) as usize;
    let lens_bytes = lens_count.checked_mul(4)?;
    if payload.len() < pos + lens_bytes {
        return None;
    }
    let mut lens = Vec::with_capacity(lens_count);
    for _ in 0..lens_count {
        let mut b = [0u8; 4];
        b.copy_from_slice(&payload[pos..pos + 4]);
        lens.push(u32::from_le_bytes(b));
        pos += 4;
    }
    let lens = if lens_count == 0 { None } else { Some(lens) };

    // Perspective-seq section.
    let written_ms = u64::from_le_bytes(*payload.get(pos..)?.first_chunk()?);
    pos += 8;
    let perspective_seq = {
        let present = *payload.get(pos)?;
        pos += 1;
        match present {
            0 => None,
            1 => {
                if payload.len() < pos + 12 {
                    return None;
                }
                let mut logical = [0u8; 4];
                logical.copy_from_slice(&payload[pos..pos + 4]);
                let mut node = [0u8; 8];
                node.copy_from_slice(&payload[pos + 4..pos + 12]);
                pos += 12;
                Some(kiseki_log::intent::PerspectiveSeq(
                    kiseki_common::time::HybridLogicalClock {
                        physical_ms: written_ms,
                        logical: u32::from_le_bytes(logical),
                        node_id: kiseki_common::ids::NodeId(u64::from_le_bytes(node)),
                    },
                ))
            }
            _ => return None,
        }
    };

    let (made, note) = match &payload[pos..] {
        [] => (None, &[][..]),
        rest => {
            let (made, note) = postcard::take_from_bytes(rest).ok()?;
            (Some(made), note)
        }
    };

    let create = (
        CompositionId(comp_uuid),
        NamespaceId(ns_uuid),
        size,
        name,
        lens,
        perspective_seq,
        made,
        written_ms,
    );
    Some((create, note))
}

/// Encode the Create payload of what NFS makes under a name: no chunks, and
/// the synchronous path, so no sequence. `rights` says who may do what with it.
///
/// # Errors
/// `CompositionError::Storage` if `node` cannot be encoded.
pub fn encode_node_create_payload(
    comp_id: CompositionId,
    namespace_id: NamespaceId,
    name: &str,
    node: &NodeCreate,
    rights: &RightsNote,
) -> Result<Vec<u8>, CompositionError> {
    encode_flush_payload(comp_id, namespace_id, name, 0, node, rights)
}

/// The same with data, for a file that has its name on a condition.
///
/// # Errors
/// As [`encode_node_create_payload`].
pub fn encode_flush_payload(
    comp_id: CompositionId,
    namespace_id: NamespaceId,
    name: &str,
    size: u64,
    node: &NodeCreate,
    rights: &RightsNote,
) -> Result<Vec<u8>, CompositionError> {
    let mut out =
        encode_composition_create_payload(comp_id, namespace_id, size, Some(name), &[], None);
    describe_object(&mut out, node, rights)?;
    Ok(out)
}

/// Say in the Create payload of an object what `node` says of it, and `rights`
/// of who may do what with it.
///
/// # Errors
/// `CompositionError::Storage` if that cannot be encoded.
pub fn describe_object(
    payload: &mut Vec<u8>,
    node: &NodeCreate,
    rights: &RightsNote,
) -> Result<(), CompositionError> {
    let node = postcard::to_stdvec(node).map_err(crate::persistent::PersistentStoreError::from)?;
    payload.extend_from_slice(&node);
    rights.append_to(payload)
}

/// Encode the payload of a Rename, of a Delete by name, or of a change of
/// rights.
///
/// # Errors
/// `CompositionError::Storage` if it cannot be encoded.
pub fn encode_named_change(
    change: &NamedChange,
    note: &RightsNote,
) -> Result<Vec<u8>, CompositionError> {
    let mut out =
        postcard::to_stdvec(change).map_err(crate::persistent::PersistentStoreError::from)?;
    note.append_to(&mut out)?;
    Ok(out)
}

/// Encode a composition-update delta payload.
#[must_use]
pub fn encode_composition_update_payload(comp_id: CompositionId, bytes_written: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(COMPOSITION_UPDATE_PAYLOAD_LEN);
    out.extend_from_slice(comp_id.0.as_bytes());
    out.extend_from_slice(&bytes_written.to_le_bytes());
    out
}

/// Decode a composition-update delta payload.
///
/// Returns `None` if the length doesn't match
/// [`COMPOSITION_UPDATE_PAYLOAD_LEN`].
#[must_use]
pub fn decode_composition_update_payload(payload: &[u8]) -> Option<(CompositionId, u64)> {
    if payload.len() != COMPOSITION_UPDATE_PAYLOAD_LEN {
        return None;
    }
    let comp_uuid = uuid::Uuid::from_slice(&payload[0..16]).ok()?;
    let mut size_bytes = [0u8; 8];
    size_bytes.copy_from_slice(&payload[16..24]);
    let size = u64::from_le_bytes(size_bytes);
    Some((CompositionId(comp_uuid), size))
}

/// Encode a composition-delete delta payload.
#[must_use]
pub fn encode_composition_delete_payload(comp_id: CompositionId) -> Vec<u8> {
    comp_id.0.as_bytes().to_vec()
}

/// Decode a composition-delete delta payload.
///
/// Returns `None` if the length doesn't match
/// [`COMPOSITION_DELETE_PAYLOAD_LEN`].
#[must_use]
pub fn decode_composition_delete_payload(payload: &[u8]) -> Option<CompositionId> {
    if payload.len() != COMPOSITION_DELETE_PAYLOAD_LEN {
        return None;
    }
    let comp_uuid = uuid::Uuid::from_slice(&payload[0..16]).ok()?;
    Some(CompositionId(comp_uuid))
}

/// A composition — metadata describing how to assemble chunks into a
/// coherent data unit (file or object).
///
/// Serde derives: ADR-040 stores compositions through the
/// [`crate::persistent::CompositionStorage`] trait (currently
/// fjall-backed; ADR-022 successor) using postcard encoding. All
/// fields are concrete (no `HashMap` / `HashSet`) so postcard's
/// encoding is deterministic across runs.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Composition {
    /// Composition identifier.
    pub id: CompositionId,
    /// Owning tenant (I-X1).
    pub tenant_id: OrgId,
    /// Parent namespace.
    pub namespace_id: NamespaceId,
    /// Shard this composition's deltas live in.
    pub shard_id: ShardId,
    /// Ordered list of chunk references.
    pub chunks: Vec<ChunkRef>,
    /// Current version number.
    pub version: u64,
    /// Total size in bytes.
    pub size: u64,
    /// Whether the data came with the delta. If `chunks` has an id then, it is
    /// the key of the bytes in the small-object store, and not a chunk.
    pub has_inline_data: bool,
    /// Optional Content-Type carried through PUT → GET (RFC 6838).
    /// Stored on the composition so it survives across gateway
    /// instances (per ADV-PA-4: a per-`S3State` `HashMap` loses the
    /// header on multi-gateway deployments).
    pub content_type: Option<SealedAttribute>,
    /// Per-chunk plaintext length, when the chunks do **not** fit the
    /// regular `MAX_PLAINTEXT_PER_CHUNK` grid that the write path
    /// produces. Currently set only by `complete_multipart`: S3
    /// multipart parts are 1:1 with chunks but have arbitrary sizes
    /// (the regular PUT path always splits at `MAX_PLAINTEXT_PER_CHUNK`
    /// boundaries, so for those the read path can derive each chunk's
    /// position by index × `MAX_PLAINTEXT_PER_CHUNK`).
    ///
    /// `Vec::new()` is the "regular grid" sentinel — keep using the
    /// legacy index math. A non-empty vec must have the same length
    /// as `chunks` and gives the read path each chunk's plaintext
    /// length directly, so the offset of chunk `i` in the file is
    /// `chunk_plaintext_lens[0..i].sum()`.
    #[serde(default)]
    pub chunk_plaintext_lens: Vec<u32>,
    /// ADR-048 §"`ChunkRef` extends" per-chunk `Hot`/`Cold` tag. Empty (the
    /// serde default) means every chunk is implicit `Hot` in the
    /// pool the composition was created in — preserves backwards
    /// compatibility with pre-ADR-048 records. A non-empty vec must
    /// have the same length as `chunks`; entries flip to
    /// `ChunkRefLocation::Cold { slab_id, offset_in_slab, length }`
    /// when the slab-EC compactor migrates the chunk to a slab.
    #[serde(default)]
    pub chunk_locations: Vec<kiseki_common::ChunkRefLocation>,
    /// File, directory or symlink.
    pub node: Node,
    /// The `hashed_key` of its Create (I-V2). All that the log says about it
    /// later has the same, so it is in the same shard, after the Create, also
    /// when the object has lost its name. Zero without a log.
    ///
    /// A row that a split gives to another shard gets the key it moved by.
    pub hashed_key: [u8; 32],
    /// The shard that counts the references to its chunks, if that is no
    /// longer the one whose log its entries are in (ADR-033 §3a).
    pub refs_in: Option<ShardId>,
}

impl Composition {
    /// ADR-048 §"Read path" — resolve the storage location of
    /// `chunks[i]`. When `chunk_locations` is empty (the
    /// pre-amendment case), returns an implicit Hot in the empty
    /// pool — callers fall through to the existing single-pool path.
    /// Out-of-range index returns the same implicit Hot.
    #[must_use]
    pub fn location_for(&self, chunk_idx: usize) -> kiseki_common::ChunkRefLocation {
        self.chunk_locations.get(chunk_idx).cloned().unwrap_or(
            kiseki_common::ChunkRefLocation::Hot {
                pool_name: String::new(),
            },
        )
    }
}

/// Result of a delete operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DeleteResult {
    /// Composition was removed. Contains chunk IDs whose refcounts should
    /// be decremented.
    Removed(Vec<ChunkId>),
    /// A delete marker (tombstone) was appended because versioning is
    /// enabled. No chunk refcounts are changed.
    DeleteMarker,
}

/// Composition operations trait.
///
/// All methods are sync — they operate on in-memory state only.
/// Log emission (Raft consensus) is handled by the gateway after
/// releasing the composition lock, avoiding lock-across-await
/// serialization (ADR-032).
///
/// **B1 (2026-05-06):** all writes take `&self`. Concurrent callers
/// no longer need an outer `Arc<Mutex<CompositionStore>>` — the
/// `CompositionStore` holds its own short-lived locks per field
/// (storage, namespaces, multiparts), so two writers operating on
/// disjoint state run in parallel.
/// Conditional-check evaluator passed by the gateway into
/// [`CompositionStore::create_with_name_conditional`]. The store holds
/// the storage lock across the lookup + check + write, so the check
/// runs against the SAME forward-binding state the subsequent put
/// uses for its cascade decision — no race window between the
/// conditional evaluation and the binding update.
///
/// Kept as a trait (not a concrete enum) so the protocol layer
/// owns the conditional taxonomy: S3 carries `If-None-Match` /
/// `If-Match`, NFS4 carries `OPEN4_CREATE_GUARDED4`, etc. The
/// composition store doesn't need to know which protocol asked.
pub trait ConditionalCheck {
    /// Returns `Ok(())` when the write may proceed, `Err(reason)`
    /// when the precondition fails. `existing` is the
    /// `(ns, name) → comp_id` lookup result observed under the
    /// storage lock; `None` means no prior binding.
    ///
    /// # Errors
    /// Returns the human-readable reason that surfaces as
    /// `CompositionError::PreconditionFailed` and ultimately as
    /// HTTP 412 (S3) / `NFS4ERR_EXIST` (NFS).
    fn check(&self, existing: Option<CompositionId>) -> Result<(), String>;
}

/// Operations on the in-memory composition store.
///
/// Implementations include the canonical [`CompositionStore`] (lock-
/// per-shard hash maps) and the persistent overlay used by ADR-040
/// rev-3+ deployments. The trait surface is the contract the
/// gateway, hydrator, and Raft apply path all program against.
pub trait CompositionOps {
    /// Create a new composition in a namespace.
    fn create(
        &self,
        namespace_id: NamespaceId,
        chunks: Vec<ChunkRef>,
        size: u64,
    ) -> Result<CompositionId, CompositionError>;

    /// Read a composition by ID. Returns an owned `Composition`
    /// (ADR-040 — the persistent backend can't lend across a backend
    /// transaction / batch).
    fn get(&self, id: CompositionId) -> Result<Composition, CompositionError>;

    /// Delete a composition. Returns `DeleteMarker` if versioning is
    /// enabled on the namespace.
    fn delete(&self, id: CompositionId) -> Result<DeleteResult, CompositionError>;

    /// Rename a composition. Returns `CrossShardRename` if source and
    /// target are on different shards (I-L8).
    fn rename(
        &self,
        id: CompositionId,
        target_namespace: NamespaceId,
    ) -> Result<(), CompositionError>;

    /// Update a composition — creates a new version with new chunk refs.
    fn update(
        &self,
        id: CompositionId,
        chunks: Vec<ChunkRef>,
        size: u64,
    ) -> Result<u64, CompositionError>;

    /// Start a multipart upload.
    fn start_multipart(&self, namespace_id: NamespaceId) -> Result<String, CompositionError>;

    /// Upload a single part of a multipart upload.
    fn upload_part(
        &self,
        upload_id: &str,
        part_number: u32,
        chunk: ChunkRef,
        size: u64,
    ) -> Result<(), CompositionError>;

    /// Abort a multipart upload — marks parts for GC.
    fn abort_multipart(&self, upload_id: &str) -> Result<(), CompositionError>;

    /// Finalize a multipart upload — makes the composition visible (I-L5).
    fn finalize_multipart(&self, upload_id: &str) -> Result<CompositionId, CompositionError>;
}

/// Composition store — wraps a `CompositionStorage` backend.
///
/// Phase 17 ADR-040 introduces the `CompositionStorage` seam so the
/// same struct can be backed by either an in-memory `HashMap` (tests,
/// single-node deployments) or a fjall-backed sibling that survives
/// restart (`FjallStorage`, ADR-022 successor). `namespaces` and
/// `multiparts` stay in-memory regardless (ADR-040 §D11). When a
/// `LogOps` is attached via `with_log`, mutations emit deltas to the
/// log shard.
///
/// Method semantics that changed in ADR-040:
///
/// - `get` and `list_by_namespace` now return owned `Composition`
///   values (the persistent backend can't lend references across a
///   backend transaction / batch). All call sites accept this since
///   `Composition` is `Clone` and the field accesses they perform
///   work uniformly on owned + borrowed values.
///
/// **B1 (2026-05-06):** all public methods take `&self`; per-field
/// locks (storage in `Mutex`, namespaces in `RwLock`, multiparts in
/// `Mutex`) so concurrent writers operating on disjoint state
/// proceed in parallel. The previous outer
/// `Arc<Mutex<CompositionStore>>` in `mem_gateway` / hydrator is
/// replaced with `Arc<CompositionStore>` — the lock convoy that
/// regressed PUT throughput at concurrency ≥ 8 is gone.
pub struct CompositionStore {
    /// Storage backend behind a Box for trait-object polymorphism.
    /// `CompositionStorage`'s methods all take `&self` (fjall's
    /// internal journal-mutex serialises commits; the in-memory
    /// backend uses interior mutability) so concurrent writers
    /// don't serialise on an outer Mutex. Cross-call atomicity for
    /// `name_lookup` + `put_with_name` is preserved via per-name
    /// shard locks (`name_locks`) rather than a single store-wide
    /// lock — concurrent PUTs to *different* names parallelise;
    /// concurrent PUTs to the *same* name still serialise to keep
    /// `If-None-Match: *` race-free.
    pub(crate) storage: Box<dyn crate::persistent::CompositionStorage>,
    /// Per-`(ns, name)` shard locks for the create-with-name +
    /// conditional-check critical section. 256 shards is enough for
    /// realistic key distributions; fewer would cause coincidental
    /// contention, more would waste memory with no practical
    /// benefit.
    name_locks: Box<[parking_lot::Mutex<()>; NAME_LOCK_SHARDS]>,
    /// Per-`composition_id` shard locks for read-modify-write
    /// methods (`update`, `delete`, `rename`, `set_content_type`,
    /// `update_at`, `delete_at`). Without these, two concurrent
    /// updates to the same composition could both read v=1, both
    /// write v=2, and one update would silently disappear.
    /// Different `composition_id`s hash to different shards →
    /// concurrent updates to *distinct* compositions parallelise.
    id_locks: Box<[parking_lot::Mutex<()>; ID_LOCK_SHARDS]>,
    namespaces: parking_lot::RwLock<HashMap<NamespaceId, Namespace>>,
    multiparts: parking_lot::Mutex<HashMap<String, (MultipartUpload, NamespaceId)>>,
    /// The objects of [`MultipartUpload::sent`]. Written under the id's lock.
    sent_completions: parking_lot::Mutex<HashMap<CompositionId, Completion>>,
    rooms: Rooms,
    /// See [`Self::bases`].
    bases: parking_lot::Mutex<HashMap<ShardId, u64>>,
    /// Up to where each shard's log is applied, with all that a store in
    /// memory has to do for it. The stored position is ahead of that while a
    /// hydrator syncs its batch and drains the rows of it.
    applied: parking_lot::RwLock<HashMap<ShardId, SequenceNumber>>,
    log: parking_lot::RwLock<Option<Arc<dyn LogOps + Send + Sync>>>,
    /// Composition read cache (post-V3 ADR-042 perf sweep).
    ///
    /// `CompositionStore::get` was 14.74% of CPU at 64 KiB GET in the
    /// post-V3 native flame because every lookup took the storage
    /// `Mutex` and round-tripped through fjall's LSM. The LRU shaves
    /// the storage hit on hot keys while keeping the storage backend
    /// the source of truth — mutations invalidate the entry under the
    /// same storage lock that publishes the new value, so a hit is
    /// always a value that was committed at the time of insertion.
    ///
    /// Lock-ordering invariant (the only thing that makes this
    /// correct): cache entries are inserted on a get-miss while the
    /// storage `Mutex` is held, and removed by mutators while the
    /// storage `Mutex` is held. Cache hits don't touch storage at
    /// all — they're a snapshot read of a value that was once
    /// published. Subsequent mutations clear the entry, so a read
    /// after a mutation either misses the cache (re-fetches from
    /// storage) or hits a fresh post-mutation entry.
    read_cache: parking_lot::Mutex<LruCache<CompositionId, Composition>>,
    /// ADR-048 — hot-tier eviction hook invoked after a successful
    /// hydration batch commit when `migrated_chunk_evictions` is
    /// non-empty. The gateway wires this to the chunk store's
    /// refcount-decrement path so chunks freshly migrated into a
    /// slab can release their hot-tier copy (I-SE4). `None` on a
    /// store that hasn't been wired (single-node test fixtures); the
    /// commit path no-ops in that case.
    eviction_sink: parking_lot::RwLock<Option<Arc<dyn ChunkEvictionSink + Send + Sync>>>,
    /// Wakes the hydrators for a waiting read, and the reads once a batch
    /// has been applied.
    hydration: crate::hydration_signal::HydrationSignal,
    /// See [`Self::pinned`].
    pinned: crate::pinned::PinnedStates,
    /// P4 (#226) — UNEVICTABLE volatile overlay: composition rows whose
    /// Create delta is not known to be in the log yet. The hydrator drains a
    /// row after the delta's batch commits (`drain_pending`). With a log,
    /// nothing else stores a row: a writer that stored its own could undo a
    /// later delta the hydrator had already applied.
    ///
    /// I-V2: NO read answers from here. A read may only ask which
    /// acknowledged rows it should wait for (`pending_named`, `pending_in`).
    /// The writers' own checks (conditional PUT, Content-Type) see it.
    ///
    /// HARD CONSTRAINT: this overlay must NOT be visible through the
    /// `CompositionStorage` trait (`with_storage_locked`). The
    /// hydrator's `Staging::view` reads raw storage DELIBERATELY —
    /// that bypass is what makes the ingress node's own hydrator
    /// stage the durable fjall put for a row that exists only here.
    /// If the overlay leaked into `CompositionStorage::get`, the
    /// idempotency check in `stage_create` would see the row, skip
    /// the put, and the row would NEVER become durable (and replay
    /// could not recover it). Pinned by the
    /// `volatile_overlay_invisible_to_storage_trait` test.
    pending: parking_lot::RwLock<HashMap<CompositionId, Held>>,
    /// Name bindings for volatile rows. A pending bind is strictly newer
    /// than any durable bind on the same name for a conditional check.
    /// Drained by `comp_id`, never by name alone, so a newer pending bind on
    /// the same name survives an older comp's drain (LWW).
    pending_names: parking_lot::RwLock<PendingNames>,
    /// Objects whose Delete is in the log and not yet applied here. The row
    /// stays, or the store would be ahead of older deltas (I-V2), and a read
    /// waits for it to go.
    deleted: parking_lot::RwLock<HashMap<CompositionId, Deleted>>,
    /// Key checks already read from storage, per namespace (I-L7). A check
    /// is written once and never changes.
    name_checks: parking_lot::Mutex<HashMap<NamespaceId, [u8; 32]>>,
    /// Cap on `pending` entries (`KISEKI_COMPOSITION_PENDING_MAX`,
    /// default [`DEFAULT_COMPOSITION_PENDING_MAX`]). At the cap a create is
    /// refused with `PendingFull`, which the client retries: a durable row
    /// would show a write that is not in the log (I-V2).
    pending_max: usize,
    /// When a full overlay was last searched for expired rows.
    evicted_at: parking_lot::Mutex<Option<std::time::Instant>>,
    /// Counter: creates refused at the cap (`pending_overflows()`).
    pending_overflows: std::sync::atomic::AtomicU64,
}

/// How long after its acknowledgement a read still waits for a held row. By
/// then the shard is stuck, or the row's delta was folded away or
/// deduplicated and never comes. Such a row also gives up its slot when the
/// overlay is full.
const HELD_WAIT_MAX: std::time::Duration = std::time::Duration::from_secs(60);

/// A row in the overlay.
struct Held {
    row: Composition,
    /// When its write was acknowledged. `None`: it may still be refused.
    accepted: Option<std::time::Instant>,
    /// What it has until it is stored (`I-T2`).
    room: Option<Arc<Room>>,
}

/// A try of a completion that the log was given.
struct Completion {
    /// Whether this node has applied its Create.
    logged: bool,
    /// What the parts of its upload have.
    room: Arc<Room>,
}

impl Held {
    fn expired(&self) -> bool {
        self.accepted.is_some_and(|t| t.elapsed() >= HELD_WAIT_MAX)
    }

    /// Whether a read that asks for this row waits for it.
    fn awaited(&self) -> bool {
        self.accepted.is_some() && !self.expired()
    }
}

/// An acknowledged Delete: where it is in the log.
#[derive(Clone, Copy)]
struct Deleted {
    namespace_id: NamespaceId,
    shard_id: ShardId,
    seq: SequenceNumber,
    since: std::time::Instant,
}

/// How often a full overlay is searched for expired rows. The search visits
/// every row under the locks the hydrator needs to make room, so refused
/// creates must not each start one.
const EVICT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Volatile overlay name bindings (P4 #226), indexed both ways.
///
/// `by_name`: `(ns, token) → comp_ids`, oldest bind first. Every held bind
/// stays, because the newest may still be refused, and then the one before
/// it holds the name again.
///
/// `by_id`: `comp_id → (ns, token)` — the removal direction. Exists so
/// per-id removal (`drain_pending` / `discard_volatile` / volatile
/// delete) and `name_for` are O(1) instead of a full-map scan under
/// the write lock. The scan was #256: every hydrator drain held the
/// lock for O(overlay) per drained id, quantizing every ack-path bind
/// behind drain activity (measured −71% PUT on GCP at the P4
/// boundary).
///
/// Invariant: `by_id[id] == key` ⇔ `by_name[key]` contains `id`.
#[derive(Default)]
struct PendingNames {
    by_name: HashMap<PendingKey, Vec<CompositionId>>,
    by_id: HashMap<CompositionId, PendingKey>,
}

type PendingKey = (NamespaceId, NameToken);

impl PendingNames {
    /// Bind `key → id`, newer than every bind before it.
    fn bind(&mut self, key: PendingKey, id: CompositionId) {
        self.refused(id);
        self.by_name.entry(key).or_default().push(id);
        self.by_id.insert(id, key);
    }

    /// `id` will not happen: only its own bind goes.
    fn refused(&mut self, id: CompositionId) {
        self.remove(id, false);
    }

    /// `id` is stored: the binds before it are overwritten and go too.
    fn stored(&mut self, id: CompositionId) {
        self.remove(id, true);
    }

    fn remove(&mut self, id: CompositionId, older_too: bool) {
        let Some(key) = self.by_id.remove(&id) else {
            return;
        };
        let Some(ids) = self.by_name.get_mut(&key) else {
            return;
        };
        if let Some(at) = ids.iter().position(|i| *i == id) {
            let from = if older_too { 0 } else { at };
            for gone in ids.drain(from..=at) {
                self.by_id.remove(&gone);
            }
        }
        if ids.is_empty() {
            self.by_name.remove(&key);
        }
    }
}

/// ADR-048 hook the gateway implements to release a migrated chunk's
/// hot-tier copy after the cold-tier slab is durable + the
/// `MigrateChunkLocations` delta has applied.
///
/// `decrement_refcount` is called exactly once per `chunk_id` per
/// committed migration batch on the hydrator-commit thread. The sink
/// MUST be non-blocking — a blocking implementation back-pressures
/// the hydrator loop. The chunk-GC sweep does the actual reclaim
/// when refcount hits zero (I-SE4).
pub trait ChunkEvictionSink: Send + Sync {
    /// Decrement the local chunk store's refcount on every id in
    /// `chunk_ids`. Implementations should treat unknown ids as a
    /// silent no-op (deduped chunks that this node never persisted
    /// surface as unknown here — and that's fine; some other
    /// placement node persisted the bytes).
    fn release_migrated_chunks(&self, chunk_ids: &[kiseki_common::ids::ChunkId]);
}

/// Number of shards in the per-name lock array. 256 keeps the
/// shard-collision probability low for realistic key distributions
/// while costing only 256 × 8 bytes (`parking_lot::Mutex` word size).
pub const NAME_LOCK_SHARDS: usize = 256;

/// Number of shards in the per-id lock array. Same sizing rationale
/// as `NAME_LOCK_SHARDS` — 256 buckets, ~few KiB total.
pub const ID_LOCK_SHARDS: usize = 256;

fn name_shard(token: &NameToken) -> usize {
    // A token is a MAC over namespace and name, so its bytes are uniform.
    let n = u16::from_le_bytes([token.0[0], token.0[1]]);
    usize::from(n) % NAME_LOCK_SHARDS
}

/// Whether a rename crosses independent shard consensus domains and must
/// fail with `EXDEV` (`I-L8`).
///
/// Delegates to the Anneal-verified `is_cross_shard_exdev`. Both arms of
/// `rename` (the volatile overlay row and the durable row) previously
/// compared `shard_id != target_shard` inline, so the rule lived in two
/// places and the proven kernel had no caller at all. One helper, so a
/// third rename path cannot drift from the other two.
#[must_use]
pub fn crosses_shard_consensus_domain(src: ShardId, dst: ShardId) -> bool {
    let (src_hi, src_lo) = src.0.as_u64_pair();
    let (dst_hi, dst_lo) = dst.0.as_u64_pair();
    kiseki_log::split_merge_kernel::is_cross_shard_exdev(src_hi, src_lo, dst_hi, dst_lo)
}

fn id_shard(id: CompositionId) -> usize {
    // UUID bytes are already random — fold the high bytes into a
    // shard index without invoking SipHash for a 1-byte modulo.
    let bytes = id.0.as_bytes();
    let n = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    (n as usize) % ID_LOCK_SHARDS
}

/// Default composition read-cache capacity (entries). Each entry is
/// ~200 bytes (`Composition` has a small fixed shape + a `Vec<ChunkId>`
/// of 32-byte refs), so 65 536 entries ≈ 12 MiB at typical chunk
/// counts. Override via `KISEKI_COMPOSITION_CACHE_ENTRIES`. Setting
/// to 0 disables the cache entirely (still allocates a 1-entry LRU
/// to keep the type uniform).
pub const DEFAULT_COMPOSITION_CACHE_CAPACITY: usize = 65_536;

fn read_cache_capacity() -> NonZeroUsize {
    let cap = std::env::var("KISEKI_COMPOSITION_CACHE_ENTRIES")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(DEFAULT_COMPOSITION_CACHE_CAPACITY);
    NonZeroUsize::new(cap.max(1)).expect("capacity at least 1")
}

/// Default cap on the volatile pending overlay (entries). At ~200
/// bytes per `Composition` this bounds the overlay at ≈ 12 MiB —
/// the same sizing rationale as the read cache. The cap exists so an
/// ingress node whose hydrator falls behind can't grow the overlay
/// unboundedly; at the cap, volatile creates are refused until it
/// drains. Override via
/// `KISEKI_COMPOSITION_PENDING_MAX`.
pub const DEFAULT_COMPOSITION_PENDING_MAX: usize = 65_536;

fn pending_max_capacity() -> usize {
    std::env::var("KISEKI_COMPOSITION_PENDING_MAX")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(DEFAULT_COMPOSITION_PENDING_MAX)
}

impl CompositionStore {
    /// Create an empty composition store with the in-memory backend.
    #[must_use]
    pub fn new() -> Self {
        Self::with_storage(Box::new(crate::persistent::MemoryStorage::new()))
    }

    /// Create a composition store with an explicit storage backend
    /// (e.g. `FjallStorage` for multi-node deployments).
    #[must_use]
    pub fn with_storage(storage: Box<dyn crate::persistent::CompositionStorage>) -> Self {
        // Box the arrays to keep CompositionStore's stack footprint
        // small. parking_lot::Mutex<()> is one word per shard.
        let name_locks: Box<[parking_lot::Mutex<()>; NAME_LOCK_SHARDS]> =
            Box::new(std::array::from_fn(|_| parking_lot::Mutex::new(())));
        let id_locks: Box<[parking_lot::Mutex<()>; ID_LOCK_SHARDS]> =
            Box::new(std::array::from_fn(|_| parking_lot::Mutex::new(())));
        Self {
            storage,
            name_locks,
            id_locks,
            namespaces: parking_lot::RwLock::new(HashMap::new()),
            multiparts: parking_lot::Mutex::new(HashMap::new()),
            sent_completions: parking_lot::Mutex::new(HashMap::new()),
            rooms: Rooms::default(),
            bases: parking_lot::Mutex::new(HashMap::new()),
            applied: parking_lot::RwLock::new(HashMap::new()),
            log: parking_lot::RwLock::new(None),
            read_cache: parking_lot::Mutex::new(LruCache::new(read_cache_capacity())),
            eviction_sink: parking_lot::RwLock::new(None),
            hydration: crate::hydration_signal::HydrationSignal::default(),
            pinned: crate::pinned::PinnedStates::default(),
            pending: parking_lot::RwLock::new(HashMap::new()),
            pending_names: parking_lot::RwLock::new(PendingNames::default()),
            deleted: parking_lot::RwLock::new(HashMap::new()),
            name_checks: parking_lot::Mutex::new(HashMap::new()),
            pending_max: pending_max_capacity(),
            evicted_at: parking_lot::Mutex::new(None),
            pending_overflows: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Override the volatile-overlay cap. Test/bench hook — exercising
    /// the overflow fallback shouldn't require 65 536 inserts.
    #[must_use]
    pub fn with_pending_max(mut self, max: usize) -> Self {
        self.pending_max = max;
        self
    }

    /// ADR-048 — register the gateway-side chunk eviction sink. The server
    /// registers none, so that the hot copy of a migrated chunk stays (I-L5):
    /// this node's own count does not say that no other object needs it.
    pub fn set_eviction_sink(&self, sink: Arc<dyn ChunkEvictionSink + Send + Sync>) {
        *self.eviction_sink.write() = Some(sink);
    }

    /// ADR-048 — list compositions in a namespace. Surfaced from the
    /// storage trait so the slab-EC compactor can scan candidates
    /// without taking a dep on the persistent layer.
    pub fn list_namespace_compositions(&self, ns: NamespaceId) -> Vec<Composition> {
        self.storage.list_in_namespace(ns).unwrap_or_default()
    }

    /// ADR-048 — invoke the eviction sink with the given chunk IDs.
    /// No-op when no sink is wired. Called by the hydrator's commit
    /// path after a successful `apply_hydration_batch`.
    pub fn invoke_eviction_sink(&self, chunk_ids: &[kiseki_common::ids::ChunkId]) {
        if chunk_ids.is_empty() {
            return;
        }
        if let Some(sink) = self.eviction_sink.read().clone() {
            sink.release_migrated_chunks(chunk_ids);
        }
    }

    /// Drop every cached `(CompositionId, Composition)` entry.
    ///
    /// Used by the hydrator after `apply_hydration_batch` — that path
    /// mutates the storage backend through `with_storage_locked` and
    /// the LRU here would otherwise serve pre-batch values for
    /// composition ids the hydrator just rewrote. Hot path on
    /// followers; no-op when the cache is empty.
    pub fn clear_cache(&self) {
        // A read may have a row in hand as it was, under the lock of its id.
        for ids in &self.id_locks {
            drop(ids.lock());
        }
        self.read_cache.lock().clear();
    }

    /// Drop a single composition's cache entry. Used by the hydrator
    /// when it knows the exact composition ids touched by an applied
    /// batch (cheaper than `clear_cache` when the hot working set is
    /// large but the batch is small).
    pub fn invalidate_cache(&self, id: CompositionId) {
        // A read that has the row as it was has put it into the cache by now.
        let _g = self.id_locks[id_shard(id)].lock();
        self.read_cache.lock().pop(&id);
    }

    /// Run a closure with direct access to the storage backend.
    /// Trait methods all take `&self` (post-Mutex-removal refactor)
    /// so the closure has lock-free access; concurrent writers in
    /// other `CompositionStore` methods are serialized only by their
    /// per-name / per-id shard locks where atomicity is required.
    /// The hydrator uses this for `apply_hydration_batch` (still
    /// the only caller that needs typed access to the storage
    /// handle).
    pub fn with_storage_locked<R>(
        &self,
        f: impl FnOnce(&dyn crate::persistent::CompositionStorage) -> R,
    ) -> R {
        f(&*self.storage)
    }

    /// Attach a log store for delta emission. `&self` so callers can
    /// install the log on a `CompositionStore` shared via `Arc`
    /// (the post-B1 gateway shape).
    pub fn install_log(&self, log: Arc<dyn LogOps + Send + Sync>) {
        *self.log.write() = Some(log);
    }

    /// Builder-style log attachment for callers that still own the
    /// store by value (tests, single-threaded setup).
    #[must_use]
    pub fn with_log(self, log: Arc<dyn LogOps + Send + Sync>) -> Self {
        *self.log.write() = Some(log);
        self
    }

    /// Get a clone of the attached log store (if any). Returns owned
    /// because callers route the log through `Arc::clone` anyway and
    /// holding a reference would force the read-lock guard to live
    /// across `.await`.
    #[must_use]
    pub fn log(&self) -> Option<Arc<dyn LogOps + Send + Sync>> {
        self.log.read().clone()
    }

    /// Register a namespace.
    pub fn add_namespace(&self, ns: Namespace) {
        self.namespaces.write().insert(ns.id, ns);
    }

    /// Register a namespace unless there is one with its id, which is then
    /// left as it is and returned.
    pub fn add_namespace_if_absent(&self, ns: Namespace) -> Option<Namespace> {
        match self.namespaces.write().entry(ns.id) {
            std::collections::hash_map::Entry::Occupied(there) => Some(there.get().clone()),
            std::collections::hash_map::Entry::Vacant(place) => {
                place.insert(ns);
                None
            }
        }
    }

    /// Register every namespace the log recorded in this store (ADR-040
    /// §D11), replacing what is registered under the same id. For a boot
    /// without a control plane, where the log is the only place a
    /// namespace exists and its delta is not replayed. Returns how many.
    ///
    /// # Errors
    /// A backend read or decode failure; nothing is registered then.
    pub fn restore_namespaces(&self) -> Result<usize, crate::persistent::PersistentStoreError> {
        let recorded = self.storage.namespaces()?;
        let n = recorded.len();
        for ns in recorded {
            self.add_namespace(ns);
        }
        Ok(n)
    }

    /// Remove a namespace registration. Used by `register_new_namespace`
    /// to roll back after a Raft replication failure (ADR-040 Phase 18).
    /// Returns the removed namespace if it was registered.
    pub fn remove_namespace(&self, id: NamespaceId) -> Option<Namespace> {
        self.namespaces.write().remove(&id)
    }

    /// Clear all namespace registrations (gateway crash simulation).
    pub fn clear_namespaces(&self) {
        self.namespaces.write().clear();
    }

    /// Get a namespace, returning an owned clone (so the read-lock
    /// guard doesn't leak to callers).
    #[must_use]
    pub fn namespace(&self, id: NamespaceId) -> Option<Namespace> {
        self.namespaces.read().get(&id).cloned()
    }

    /// Snapshot every registered namespace. Used by
    /// `InMemoryGateway::new` to prime its lock-free
    /// `namespace_meta` cache from a pre-populated store, so
    /// constructing a gateway from a store that already has
    /// namespaces (test setup, restart, hydration) doesn't need a
    /// follow-up `gateway.add_namespace(...)` call to enforce
    /// `read_only` etc.
    #[must_use]
    pub fn list_namespaces(&self) -> Vec<Namespace> {
        self.namespaces.read().values().cloned().collect()
    }

    /// Total composition count.
    ///
    /// # Errors
    ///
    /// Returns `CompositionError::Storage` if the storage backend
    /// fails (rare; only persistent backends fail this).
    pub fn count(&self) -> Result<u64, CompositionError> {
        Ok(self.storage.count()?)
    }

    /// List all compositions in a namespace. Returns owned
    /// `Composition` values (ADR-040 — the persistent backend can't
    /// lend across a backend transaction / batch).
    ///
    /// # Errors
    ///
    /// Returns `CompositionError::Storage` on storage failure.
    pub fn list_by_namespace(
        &self,
        ns_id: NamespaceId,
    ) -> Result<Vec<Composition>, CompositionError> {
        Ok(self.storage.list_in_namespace(ns_id)?)
    }

    /// Attach a Content-Type (RFC 6838), sealed under the composition's own key
    /// (I-L7). Only for a store without a log: with one it is in the object's
    /// Create, and only the hydrator stores it (I-V2).
    ///
    /// # Errors
    /// `CompositionNotFound`; `Storage` on backend failure; `Name` if it cannot
    /// be sealed.
    pub fn set_content_type(
        &self,
        id: CompositionId,
        content_type: &str,
        key: &dyn NameKey,
    ) -> Result<(), CompositionError> {
        let content_type = Some(key.seal_attribute(id, content_type)?);
        let _g = self.id_locks[id_shard(id)].lock();
        let mut comp = self
            .storage
            .get(id)?
            .ok_or(CompositionError::CompositionNotFound(id))?;
        comp.content_type = content_type;
        self.storage.put(comp)?;
        self.read_cache.lock().pop(&id);
        Ok(())
    }

    /// Create a composition where the chunks do not fit the regular
    /// `MAX_PLAINTEXT_PER_CHUNK` write-grid (currently used only by
    /// S3 multipart uploads, where parts are 1:1 with chunks but have
    /// arbitrary plaintext sizes). The supplied `chunk_plaintext_lens`
    /// must have the same length as `chunks`.
    ///
    /// # Errors
    ///
    /// Returns `CompositionError::NamespaceNotFound` /
    /// `CompositionError::ReadOnlyNamespace` for the usual reasons,
    /// plus `CompositionError::InvalidArgument` when the lens vec
    /// length doesn't match the chunks vec length.
    pub fn create_with_lens(
        &self,
        namespace_id: NamespaceId,
        chunks: Vec<ChunkRef>,
        chunk_plaintext_lens: Vec<u32>,
        size: u64,
    ) -> Result<CompositionId, CompositionError> {
        let id = CompositionId(uuid::Uuid::new_v4());
        self.create_as(false, id, namespace_id, chunks, chunk_plaintext_lens, size)
    }

    /// [`Self::create_with_lens`] under a chosen id; `held` keeps the row
    /// pending instead of storing it.
    fn create_as(
        &self,
        held: bool,
        id: CompositionId,
        namespace_id: NamespaceId,
        chunks: Vec<ChunkRef>,
        chunk_plaintext_lens: Vec<u32>,
        size: u64,
    ) -> Result<CompositionId, CompositionError> {
        if chunk_plaintext_lens.len() != chunks.len() {
            return Err(CompositionError::InvalidArgument(format!(
                "chunk_plaintext_lens length {} != chunks length {}",
                chunk_plaintext_lens.len(),
                chunks.len(),
            )));
        }
        let ns_snap = {
            let nss = self.namespaces.read();
            let ns = nss
                .get(&namespace_id)
                .ok_or(CompositionError::NamespaceNotFound(namespace_id))?;
            if ns.read_only {
                return Err(CompositionError::ReadOnlyNamespace(namespace_id));
            }
            (ns.tenant_id, ns.shard_id)
        };

        let has_inline_data = chunks.is_empty() && size > 0 && size <= INLINE_DATA_THRESHOLD;
        let comp = Composition {
            id,
            tenant_id: ns_snap.0,
            namespace_id,
            shard_id: ns_snap.1,
            chunks,
            version: 1,
            size,
            has_inline_data,
            content_type: None,
            chunk_plaintext_lens,
            chunk_locations: Vec::new(),
            node: Node::written_now(),
            hashed_key: [0; 32],
            refs_in: None,
        };
        if held {
            self.hold(comp)?;
        } else {
            self.storage.put(comp)?;
        }
        Ok(id)
    }

    /// Install a composition with a leader-assigned id (Phase 16f
    /// follower hydration).
    ///
    /// Mirrors `create()` but uses the supplied `comp_id` instead of
    /// generating a fresh UUID, so a follower can rebuild its store
    /// from the Raft-replicated delta log. Idempotent — a second call
    /// with the same id is a no-op.
    ///
    /// # Errors
    ///
    /// Returns `CompositionError::NamespaceNotFound` if the namespace
    /// hasn't been registered on this node yet (the bootstrap
    /// namespace is registered at server startup; tenant-specific
    /// namespaces would need their own replication path).
    pub fn create_at(
        &self,
        comp_id: CompositionId,
        namespace_id: NamespaceId,
        chunks: Vec<ChunkRef>,
        size: u64,
    ) -> Result<(), CompositionError> {
        // Snapshot namespace metadata under the namespaces read lock
        // (does NOT hold across the storage write below — the
        // storage Mutex is independent).
        let ns_meta = self
            .namespaces
            .read()
            .get(&namespace_id)
            .map(|ns| (ns.tenant_id, ns.shard_id))
            .ok_or(CompositionError::NamespaceNotFound(namespace_id))?;
        let _g = self.id_locks[id_shard(comp_id)].lock();
        if self.storage.get(comp_id)?.is_some() {
            return Ok(()); // already hydrated — idempotent
        }
        let has_inline_data = chunks.is_empty() && size > 0 && size <= INLINE_DATA_THRESHOLD;
        let comp = Composition {
            id: comp_id,
            tenant_id: ns_meta.0,
            namespace_id,
            shard_id: ns_meta.1,
            chunks,
            version: 1,
            size,
            has_inline_data,
            content_type: None,
            chunk_plaintext_lens: Vec::new(),
            chunk_locations: Vec::new(),
            node: Node::default(),
            hashed_key: [0; 32],
            refs_in: None,
        };
        self.storage.put(comp)?;
        Ok(())
    }

    // -- Name index facades (S3 per-key naming) --
    //
    // The S3 PUT/GET/DELETE/LIST path needs to address compositions
    // by user-supplied key, not just by composition_id UUID. These
    // facades route through `CompositionStorage`'s name index,
    // keeping the storage trait the single source of truth so
    // followers replay name changes via the hydration batch.

    //
    // I-L7: the caller brings the tenant's `NameKey` for each call. A name
    // is sealed before any lock is taken, and nothing here keeps the key.

    /// Refuse `key` if `ns`'s names were sealed under another one; with
    /// `record`, note it as the namespace's key if it has none yet.
    pub(crate) fn check_name_key(
        &self,
        ns: NamespaceId,
        key: &dyn NameKey,
        record: bool,
    ) -> Result<(), CompositionError> {
        let check = key.check();
        let mut seen = self.name_checks.lock();
        let stored = match seen.get(&ns) {
            Some(c) => Some(*c),
            None => self.storage.name_check(ns)?,
        };
        match stored {
            Some(c) if c != check => return Err(CompositionError::NameKeyMismatch(ns)),
            Some(_) => {}
            None if record => self.storage.name_check_record(ns, check)?,
            None => return Ok(()),
        }
        seen.insert(ns, check);
        Ok(())
    }

    /// `name` as this store keeps it, once `key` is known to be `ns`'s.
    ///
    /// # Errors
    /// `NameKeyMismatch`, `Name` if sealing fails, `Storage` on backend
    /// failure.
    pub fn seal_name(
        &self,
        ns: NamespaceId,
        name: &str,
        key: &dyn NameKey,
    ) -> Result<SealedName, CompositionError> {
        let sealed = key.seal(ns, name)?;
        self.check_name_key(ns, key, true)?;
        Ok(sealed)
    }

    /// Resolve `(namespace_id, name)` → `composition_id`.
    ///
    /// # Errors
    /// `CompositionError::Storage` on backend failure; `NameKeyMismatch`
    /// if `key` is not the one the namespace's names were sealed under.
    pub fn lookup_by_name(
        &self,
        namespace_id: NamespaceId,
        name: &str,
        key: &dyn NameKey,
    ) -> Result<Option<CompositionId>, CompositionError> {
        self.check_name_key(namespace_id, key, false)?;
        let token = key.token(namespace_id, name);
        Ok(self.storage.name_lookup(namespace_id, &token)?)
    }

    /// Reverse-lookup: `composition_id` → `(namespace_id, name)` if the
    /// composition was created with a name.
    ///
    /// # Errors
    /// `CompositionError::Storage` on backend failure; `Name` if the name
    /// does not open under `key`.
    pub fn name_for(
        &self,
        id: CompositionId,
        key: &dyn NameKey,
    ) -> Result<Option<(NamespaceId, String)>, CompositionError> {
        let Some((ns, name)) = self.storage.name_for(id)? else {
            return Ok(None);
        };
        Ok(Some((ns, key.open(&name)?)))
    }

    /// Bind `name` to `id` in `ns`. Overwrites any existing binding;
    /// the caller is responsible for pre-flight conditional checks.
    ///
    /// # Errors
    /// Returns `CompositionError::Storage` on backend failure.
    pub fn bind_name(
        &self,
        namespace_id: NamespaceId,
        name: &str,
        id: CompositionId,
        key: &dyn NameKey,
    ) -> Result<(), CompositionError> {
        let name = self.seal_name(namespace_id, name, key)?;
        Ok(self.storage.name_insert(namespace_id, name, id)?)
    }

    /// Atomic create-then-name with an optional S3-style
    /// conditional check. Holds the storage lock once across:
    ///
    /// 1. Forward `(ns, name) → comp_id` lookup (one fjall.get).
    /// 2. Conditional-header evaluation when `cond.is_some()`
    ///    (`If-None-Match: *` rejects when an existing binding is
    ///    present; `If-Match: <etag>` rejects when absent or
    ///    mismatched).
    /// 3. Composition row construction.
    /// 4. `put_with_name`.
    ///
    /// When `cond.is_some()` this
    /// replaces the prior gateway pattern of `lookup_by_name`
    /// (releases lock) + `create_with_name` (re-acquires lock,
    /// does its own pre-flight) — half the journal-mutex
    /// acquisitions and the race window between the two is closed.
    ///
    /// Strictly stronger atomicity than `create()` +
    /// `bind_name()`: no observable state where the composition
    /// exists but the name is missing, or vice versa.
    ///
    /// # Errors
    /// - `CompositionError::NamespaceNotFound` if the namespace
    ///   isn't registered locally.
    /// - `CompositionError::ReadOnlyNamespace` on read-only
    ///   tenants.
    /// - `CompositionError::PreconditionFailed(reason)` when
    ///   `cond.is_some()` and the conditional check rejects.
    /// - `CompositionError::Storage` on backend failure.
    pub fn create_with_name(
        &self,
        namespace_id: NamespaceId,
        name: &str,
        cond: Option<&dyn ConditionalCheck>,
        chunks: Vec<ChunkRef>,
        size: u64,
        key: &dyn NameKey,
    ) -> Result<CompositionId, CompositionError> {
        let ns_snap = {
            let nss = self.namespaces.read();
            let ns = nss
                .get(&namespace_id)
                .ok_or(CompositionError::NamespaceNotFound(namespace_id))?;
            if ns.read_only {
                return Err(CompositionError::ReadOnlyNamespace(namespace_id));
            }
            (ns.tenant_id, ns.shard_id)
        };

        let id = CompositionId(uuid::Uuid::new_v4());
        let has_inline_data = chunks.is_empty() && size > 0 && size <= INLINE_DATA_THRESHOLD;
        let comp = Composition {
            id,
            tenant_id: ns_snap.0,
            namespace_id,
            shard_id: ns_snap.1,
            chunks,
            version: 1,
            size,
            has_inline_data,
            content_type: None,
            chunk_plaintext_lens: Vec::new(),
            chunk_locations: Vec::new(),
            node: Node::written_now(),
            hashed_key: [0; 32],
            refs_in: None,
        };

        // Per-name shard lock holds across the lookup + (optional)
        // conditional check + put. Concurrent PUTs to *different*
        // names hash to different shards and parallelise. PUTs to
        // the *same* name still serialise on the same shard so
        // `If-None-Match: *` stays race-free. The previous design
        // held a store-wide Mutex across the same critical section
        // → measured 1/25µs ≈ 40k op/s ceiling at c=16 (we were at
        // ~33k op/s). Per-name sharding lifts the ceiling for
        // unique-name workloads (NFS, native, FUSE — fresh UUIDs
        // per PUT).
        let name = self.seal_name(namespace_id, name, key)?;
        let _g = self.name_locks[name_shard(&name.token)].lock();
        let existing = self.storage.name_lookup(namespace_id, &name.token)?;
        if let Some(cond) = cond {
            cond.check(existing)
                .map_err(CompositionError::PreconditionFailed)?;
        }
        self.refuse_directory(namespace_id, &name.token)?;
        self.storage.put_with_name(comp, namespace_id, name)?;
        Ok(id)
    }

    /// Whether this node knows of a directory in `ns`, now or earlier.
    ///
    /// # Errors
    /// The store cannot say.
    pub fn may_have_directories(&self, ns: NamespaceId) -> Result<bool, CompositionError> {
        Ok(self.storage.may_have_directories(ns)?)
    }

    /// Whether this node knows that somebody used `ns` as a file system, now or earlier: with
    /// directories, by writing a file again in place, or with a rename (ADR-033 §3b).
    ///
    /// # Errors
    /// The store cannot say.
    pub fn used_as_files(&self, ns: NamespaceId) -> Result<bool, CompositionError> {
        Ok(self.storage.used_as_files(ns)?)
    }

    /// Whether this node is at the end of the merged `shard`, and the one that it was merged into
    /// has its rows here (ADR-034 §2b).
    ///
    /// # Errors
    /// The store cannot say.
    pub fn has_given_all(&self, shard: ShardId) -> Result<bool, CompositionError> {
        let given = self.storage.given(shard)?;
        Ok(given
            .iter()
            .any(|part| part.is_whole() && part.at.is_some()))
    }

    /// Refuse to give an object the name of a directory: the names below it
    /// would lead nowhere over NFS. The caller has met the shard leader's
    /// barrier. A directory another node makes between that and the object's
    /// place in the log is not seen, nor is the namespace's first one while
    /// this node has not applied it. The directory then keeps the name, and
    /// nothing leads to the object (ADR-059 D5).
    fn refuse_directory(&self, ns: NamespaceId, name: &NameToken) -> Result<(), CompositionError> {
        if !self.storage.may_have_directories(ns)? {
            return Ok(());
        }
        let Some(id) = self.storage.name_lookup(ns, name)? else {
            return Ok(());
        };
        match self.storage.get(id)? {
            Some(row) if row.node.is_directory() => Err(CompositionError::NameIsDirectory),
            _ => Ok(()),
        }
    }

    /// Store what NFS makes under a name that nothing has. Only for a store
    /// without a log: with one, the hydrator stores it.
    ///
    /// # Errors
    /// `NameTaken`; as [`Self::create_with_name`].
    pub fn create_node(
        &self,
        id: CompositionId,
        namespace_id: NamespaceId,
        name: &str,
        node: NodeCreate,
        key: &dyn NameKey,
    ) -> Result<(), CompositionError> {
        let ns = self
            .namespace(namespace_id)
            .ok_or(CompositionError::NamespaceNotFound(namespace_id))?;
        let node = Node::of(node, |target| key.seal_attribute(id, target))?;
        let name = self.seal_name(namespace_id, name, key)?;
        let _g = self.name_locks[name_shard(&name.token)].lock();
        if self
            .storage
            .name_lookup(namespace_id, &name.token)?
            .is_some()
        {
            return Err(CompositionError::NameTaken);
        }
        let comp = Composition {
            id,
            tenant_id: ns.tenant_id,
            namespace_id,
            shard_id: ns.shard_id,
            chunks: Vec::new(),
            version: 1,
            size: 0,
            has_inline_data: false,
            content_type: None,
            chunk_plaintext_lens: Vec::new(),
            chunk_locations: Vec::new(),
            node,
            hashed_key: [0; 32],
            refs_in: None,
        };
        Ok(self.storage.put_with_name(comp, namespace_id, name)?)
    }

    /// Unbind `name` in `ns`. Returns `true` if a binding existed.
    ///
    /// # Errors
    /// Returns `CompositionError::Storage` on backend failure.
    pub fn unbind_name(
        &self,
        namespace_id: NamespaceId,
        name: &str,
        key: &dyn NameKey,
    ) -> Result<bool, CompositionError> {
        self.check_name_key(namespace_id, key, false)?;
        let token = key.token(namespace_id, name);
        Ok(self.storage.name_remove(namespace_id, &token)?)
    }

    /// Enumerate `(name, object, file)` bindings in a namespace,
    /// optionally filtered by `prefix`. Returns alphabetically by name
    /// (S3 LIST ordering).
    ///
    /// # Errors
    /// Returns `CompositionError::Storage` on backend failure.
    pub fn list_names(
        &self,
        namespace_id: NamespaceId,
        prefix: Option<&str>,
        key: &dyn NameKey,
    ) -> Result<Vec<(String, CompositionId, CompositionId)>, CompositionError> {
        self.check_name_key(namespace_id, key, false)?;
        // Tokens carry no order or prefix, so every name is opened.
        let mut out = Vec::new();
        for (sealed, id, file) in self.storage.name_list(namespace_id)? {
            let name = key.open(&sealed)?;
            if prefix.is_none_or(|p| name.starts_with(p)) {
                out.push((name, id, file));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    // -- P4 (#226): volatile create overlay --------------------------------
    //
    // Async-ack surfaces (S3, Native) create the composition row + name
    // binding here at ack time; the durable fjall materialization rides
    // the hydrator — when this node's hydrator applies the Create delta
    // it stages the put against raw storage (the overlay is invisible
    // there, see the `pending` field doc) and then drains the overlay
    // row via `drain_pending`.

    /// What the hydrator does with a `NameCondition::Continues`, for a store
    /// without a log.
    ///
    /// # Errors
    /// [`CompositionError::CompositionNotFound`]: `file` has no name there.
    /// [`CompositionError::FileChanged`]: it is not `from` any more.
    pub fn continue_file(
        &self,
        id: CompositionId,
        namespace_id: NamespaceId,
        (file, from): (CompositionId, CompositionId),
        chunks: Vec<ChunkRef>,
        size: u64,
    ) -> Result<(), CompositionError> {
        let gone = || CompositionError::CompositionNotFound(file);
        let named = self.storage.file_lookup(file)?.ok_or_else(gone)?;
        let _g = self.name_locks[name_shard(&named.name.token)].lock();
        // Again, now that nothing changes it.
        let now = self.storage.file_lookup(file)?.filter(|now| {
            now.ns == namespace_id
                && now.name.token == named.name.token
                && now.object.node.is_file()
        });
        let now = now.ok_or_else(gone)?;
        let old = now.object;
        if old.id != from {
            return Err(CompositionError::FileChanged);
        }
        let (old_id, empty) = (old.id, old.size == 0 && old.chunks.is_empty());
        let comp = Composition {
            id,
            has_inline_data: chunks.is_empty() && size > 0 && size <= INLINE_DATA_THRESHOLD,
            chunks,
            version: 1,
            size,
            content_type: None,
            chunk_plaintext_lens: Vec::new(),
            chunk_locations: Vec::new(),
            ..old
        };
        self.storage.put_with_name(comp, namespace_id, now.name)?;
        if empty {
            self.storage.remove(old_id)?;
        }
        Ok(())
    }

    /// Create a composition in the volatile pending overlay (no
    /// storage write). Mirrors [`CompositionOps::create`] except the
    /// row lands in `pending` instead of the storage backend.
    ///
    /// # Errors
    ///
    /// `NamespaceNotFound`, `ReadOnlyNamespace`; `PendingFull` at
    /// `KISEKI_COMPOSITION_PENDING_MAX`.
    pub fn create_volatile(
        &self,
        namespace_id: NamespaceId,
        chunks: Vec<ChunkRef>,
        size: u64,
    ) -> Result<CompositionId, CompositionError> {
        // Snapshot namespace metadata under the read lock without
        // holding it across the overlay/storage write (same shape as
        // `create`).
        let ns_snap = {
            let nss = self.namespaces.read();
            let ns = nss
                .get(&namespace_id)
                .ok_or(CompositionError::NamespaceNotFound(namespace_id))?;
            if ns.read_only {
                return Err(CompositionError::ReadOnlyNamespace(namespace_id));
            }
            (ns.tenant_id, ns.shard_id)
        };

        let id = CompositionId(uuid::Uuid::new_v4());
        let has_inline_data = chunks.is_empty() && size > 0 && size <= INLINE_DATA_THRESHOLD;
        let comp = Composition {
            id,
            tenant_id: ns_snap.0,
            namespace_id,
            shard_id: ns_snap.1,
            chunks,
            version: 1,
            size,
            has_inline_data,
            content_type: None,
            chunk_plaintext_lens: Vec::new(),
            chunk_locations: Vec::new(),
            node: Node::default(),
            hashed_key: [0; 32],
            refs_in: None,
        };
        self.hold(comp)?;
        Ok(id)
    }

    /// Put `comp` in the overlay, unless that is at its cap.
    fn hold(&self, comp: Composition) -> Result<(), CompositionError> {
        let mut pend = self.pending.write();
        if pend.len() >= self.pending_max && self.may_evict() {
            let mut names = self.pending_names.write();
            pend.retain(|id, h| {
                if h.expired() {
                    names.refused(*id);
                }
                !h.expired()
            });
        }
        if pend.len() >= self.pending_max {
            self.pending_overflows
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Err(CompositionError::PendingFull);
        }
        let held = Held {
            row: comp,
            accepted: None,
            room: None,
        };
        pend.insert(held.row.id, held);
        Ok(())
    }

    fn may_evict(&self) -> bool {
        let mut last = self.evicted_at.lock();
        let due = last.is_none_or(|t| t.elapsed() >= EVICT_INTERVAL);
        if due {
            *last = Some(std::time::Instant::now());
        }
        due
    }

    /// The write of held row `id` is acknowledged, so its delta is in the
    /// log or will be: reads wait for it from now on. No-op once the
    /// hydrator has drained it.
    pub fn accept_pending(&self, id: CompositionId) {
        if let Some(h) = self.pending.write().get_mut(&id) {
            h.accepted.get_or_insert_with(std::time::Instant::now);
        }
    }

    /// What the objects of `ns` add up to.
    ///
    /// # Errors
    /// The store cannot say.
    pub fn counts(&self, ns: NamespaceId) -> Result<crate::persistent::Counts, CompositionError> {
        Ok(self.storage.counts(ns)?)
    }

    /// Go through all objects, correct what [`Self::counts`] tells, and say of which namespaces it
    /// was wrong. `rest` is called after each thousand.
    ///
    /// # Errors
    /// The store cannot say.
    pub fn count_anew(
        &self,
        rest: &dyn Fn() -> bool,
    ) -> Result<Vec<(NamespaceId, crate::persistent::Counts)>, CompositionError> {
        Ok(self.storage.count_anew(rest)?)
    }

    /// Which object has the name `token` in the store.
    ///
    /// # Errors
    /// The store cannot say.
    pub fn named(
        &self,
        ns: NamespaceId,
        token: &NameToken,
    ) -> Result<Option<CompositionId>, CompositionError> {
        Ok(self.storage.name_lookup(ns, token)?)
    }

    /// How long the part `number` of an upload is. 0 if there is none.
    #[must_use]
    pub fn part_len(&self, upload_id: &str, number: u32) -> u64 {
        let uploads = self.multiparts.lock();
        let upload = uploads.get(upload_id).map(|(upload, _)| upload);
        let mut parts = upload.iter().flat_map(|u| u.parts.iter());
        parts
            .find(|p| p.part_number == number)
            .map_or(0, |p| p.size)
    }

    /// The room that is let on this node.
    #[must_use]
    pub fn rooms(&self) -> &Rooms {
        &self.rooms
    }

    /// The held row `id` has `room` until it is stored or dropped.
    pub fn keep_room(&self, id: CompositionId, room: Arc<Room>) {
        if let Some(h) = self.pending.write().get_mut(&id) {
            h.room = Some(room);
        }
    }

    /// Give back the room of rows that nobody waits for any more: they may never come.
    pub fn give_up_expired_rooms(&self) {
        let mut pending = self.pending.write();
        for held in pending.values_mut().filter(|held| held.expired()) {
            held.room = None;
        }
    }

    /// Hold a row under an id the caller chose (an NFS flush keeps the id it
    /// gave at CREATE). Idempotent: a stored or pending row stays as it is.
    ///
    /// # Errors
    /// As [`Self::create_volatile`]; `Storage` on backend failure.
    pub fn hold_at(
        &self,
        comp_id: CompositionId,
        namespace_id: NamespaceId,
        chunks: Vec<ChunkRef>,
        size: u64,
    ) -> Result<(), CompositionError> {
        let (tenant_id, shard_id) = self
            .namespaces
            .read()
            .get(&namespace_id)
            .map(|ns| (ns.tenant_id, ns.shard_id))
            .ok_or(CompositionError::NamespaceNotFound(namespace_id))?;
        let _g = self.id_locks[id_shard(comp_id)].lock();
        if self.pending.read().contains_key(&comp_id) || self.storage.get(comp_id)?.is_some() {
            return Ok(());
        }
        let has_inline_data = chunks.is_empty() && size > 0 && size <= INLINE_DATA_THRESHOLD;
        self.hold(Composition {
            id: comp_id,
            tenant_id,
            namespace_id,
            shard_id,
            chunks,
            version: 1,
            size,
            has_inline_data,
            content_type: None,
            chunk_plaintext_lens: Vec::new(),
            chunk_locations: Vec::new(),
            node: Node::default(),
            hashed_key: [0; 32],
            refs_in: None,
        })
    }

    /// Bind `name` to the pending row `id`.
    ///
    /// # Errors
    /// As [`Self::seal_name`].
    pub fn bind_name_pending(
        &self,
        namespace_id: NamespaceId,
        name: &str,
        id: CompositionId,
        key: &dyn NameKey,
    ) -> Result<(), CompositionError> {
        let name = self.seal_name(namespace_id, name, key)?;
        let _g = self.name_locks[name_shard(&name.token)].lock();
        self.refuse_directory(namespace_id, &name.token)?;
        self.pending_names
            .write()
            .bind((namespace_id, name.token), id);
        Ok(())
    }

    /// The signal between this store's hydrators and the reads that wait
    /// for them.
    #[must_use]
    pub fn hydration(&self) -> &crate::hydration_signal::HydrationSignal {
        &self.hydration
    }

    /// The states of the store that read pins need (`I-V4`).
    pub fn pinned(&self) -> &crate::pinned::PinnedStates {
        &self.pinned
    }

    /// Whether a read that asks for `ids` still waits for one of them.
    #[must_use]
    pub fn any_awaited(&self, ids: &[CompositionId]) -> bool {
        let pend = self.pending.read();
        ids.iter()
            .any(|id| pend.get(id).is_some_and(Held::awaited) || self.awaits_delete(*id))
    }

    /// The acknowledged rows a read of `name` waits for.
    #[must_use]
    pub fn pending_named(
        &self,
        namespace_id: NamespaceId,
        name: &str,
        key: &dyn NameKey,
    ) -> Vec<CompositionId> {
        let ids = {
            let names = self.pending_names.read();
            if names.by_name.is_empty() {
                return Vec::new();
            }
            let token = key.token(namespace_id, name);
            names.by_name.get(&(namespace_id, token)).cloned()
        };
        let pend = self.pending.read();
        ids.unwrap_or_default()
            .into_iter()
            .filter(|id| pend.get(id).is_some_and(Held::awaited))
            .collect()
    }

    /// The acknowledged rows and deletes a listing of `namespace_id` waits
    /// for.
    #[must_use]
    pub fn pending_in(&self, namespace_id: NamespaceId) -> Vec<CompositionId> {
        let marks: Vec<_> = {
            let deleted = self.deleted.read();
            let here = deleted
                .iter()
                .filter(|(_, d)| d.namespace_id == namespace_id);
            here.map(|(id, _)| *id).collect()
        };
        let pend = self.pending.read();
        let rows = pend.values().filter(|h| h.awaited()).map(|h| &h.row);
        let rows = rows.filter(|row| row.namespace_id == namespace_id);
        rows.map(|row| row.id)
            .chain(marks.into_iter().filter(|id| self.awaits_delete(*id)))
            .collect()
    }

    /// The Delete of `id` is entry `seq` of the shard's log: reads wait until
    /// the hydrator has applied it. There is no mark if it is applied, or an
    /// earlier Delete is marked, or at the overlay's cap: then no read waits.
    ///
    /// # Errors
    /// `CompositionNotFound` if there is no such object; `Storage` on backend
    /// failure.
    pub fn mark_deleted(
        &self,
        id: CompositionId,
        shard_id: ShardId,
        seq: SequenceNumber,
    ) -> Result<(), CompositionError> {
        let _g = self.id_locks[id_shard(id)].lock();
        let held = self.pending.read().get(&id).map(|h| h.row.clone());
        let row = match held {
            Some(row) => Some(row),
            None => self.storage.get(id)?,
        };
        let row = row.ok_or(CompositionError::CompositionNotFound(id))?;
        let mark = Deleted {
            namespace_id: row.namespace_id,
            shard_id,
            seq,
            since: std::time::Instant::now(),
        };
        // Applied, and the row is one that was created after it: a retried
        // completion has the id of the first try.
        if self.is_applied(&mark) || self.awaits_delete(id) {
            return Ok(());
        }
        let mut deleted = self.deleted.write();
        if deleted.len() >= self.pending_max && self.may_evict() {
            deleted.retain(|_, d| d.since.elapsed() < HELD_WAIT_MAX);
        }
        if deleted.len() >= self.pending_max {
            tracing::warn!("too many deletes are not applied yet: reads do not wait for this one");
            return Ok(());
        }
        deleted.insert(id, mark);
        Ok(())
    }

    /// The chunks that lose a reference when `row` is removed. The log counted
    /// none for an inline object, and another object can have a chunk with the
    /// same content (GH #263).
    #[must_use]
    pub fn released_with(&self, row: &Composition) -> Vec<ChunkId> {
        if row.has_inline_data || self.is_versioned(row.namespace_id) {
            return Vec::new();
        }
        chunk_ids(&row.chunks)
    }

    /// Whether a read of `id` waits for its Delete.
    #[must_use]
    pub fn awaits_delete(&self, id: CompositionId) -> bool {
        let mark = self.deleted.read().get(&id).copied();
        let applied = |d: &Deleted| self.applied(d.shard_id).is_ok_and(|at| at >= d.seq);
        mark.is_some_and(|d| d.since.elapsed() < HELD_WAIT_MAX && !applied(&d))
    }

    /// Up to where the log of `shard_id` is applied here: whoever sees a
    /// position also sees everything up to it, in any way it asks.
    ///
    /// # Errors
    /// `Storage` on backend failure.
    pub fn applied(&self, shard_id: ShardId) -> Result<SequenceNumber, CompositionError> {
        // Held while the storage answers: a first batch must not begin then.
        let applied = self.applied.read();
        match applied.get(&shard_id) {
            Some(at) => Ok(*at),
            None => Ok(self.storage.last_applied_seq(shard_id)?),
        }
    }

    /// The hydrator is about to store what comes after `from`.
    pub fn applying(&self, shard_id: ShardId, from: SequenceNumber) {
        self.applied.write().entry(shard_id).or_insert(from);
    }

    /// The hydrator has stored everything up to `to`, and drained it.
    pub fn set_applied(&self, shard_id: ShardId, to: SequenceNumber) {
        self.applied.write().insert(shard_id, to);
    }

    /// What was here of `shard` was dropped, unless this node had come to its end.
    pub(crate) fn dropped(&self, shard: ShardId) {
        // What the storage says holds from now on.
        self.applied.write().remove(&shard);
        self.clear_cache();
    }

    fn is_applied(&self, delete: &Deleted) -> bool {
        let applied = self.storage.last_applied_seq(delete.shard_id);
        applied.is_ok_and(|at| at >= delete.seq)
    }

    /// Drop the mark of a Delete that is applied, or whose row is gone: a
    /// split or a shard base can bring that about too. The caller holds the
    /// lock of the id.
    fn unmark_deleted(&self, id: CompositionId) {
        let Some(mark) = self.deleted.read().get(&id).copied() else {
            return;
        };
        if self.is_applied(&mark) || matches!(self.storage.get(id), Ok(None)) {
            self.deleted.write().remove(&id);
        }
    }

    fn is_versioned(&self, namespace_id: NamespaceId) -> bool {
        let namespaces = self.namespaces.read();
        namespaces
            .get(&namespace_id)
            .is_some_and(|ns| ns.versioning_enabled)
    }

    /// A base of `shard` was installed: it may hold rows that are held here and
    /// cached here, and their deltas will not come.
    pub fn base_installed(&self, shard: ShardId) {
        *self.bases.lock().entry(shard).or_default() += 1;
        self.clear_cache();
        let mut held: Vec<CompositionId> = self.pending.read().keys().copied().collect();
        held.extend(self.sent_completions.lock().keys());
        for id in held {
            if matches!(self.storage.get(id), Ok(Some(_))) {
                self.drain_pending(id);
            }
        }
        let deleted: Vec<CompositionId> = self.deleted.read().keys().copied().collect();
        for id in deleted {
            let _g = self.id_locks[id_shard(id)].lock();
            self.unmark_deleted(id);
        }
    }

    /// How many bases of `shard` came here since the process began. Each leads past entries that this node
    /// never judges, and what one of them made can have been replaced and removed since: then
    /// neither an outcome nor a row says that it was there (ADR-040 §D12).
    #[must_use]
    pub fn bases(&self, shard: ShardId) -> u64 {
        self.bases.lock().get(&shard).copied().unwrap_or(0)
    }

    /// The same of every shard of which one came.
    #[must_use]
    pub fn all_bases(&self) -> HashMap<ShardId, u64> {
        self.bases.lock().clone()
    }

    /// A row as its writer sees it: pending or stored.
    ///
    /// # Errors
    /// As [`CompositionOps::get`].
    pub fn get_written(&self, id: CompositionId) -> Result<Composition, CompositionError> {
        if let Some(held) = self.pending.read().get(&id) {
            return Ok(held.row.clone());
        }
        self.get(id)
    }

    /// Whose a row is and where, as its writer sees it. Reads later on are as fast or slow as if
    /// nobody had asked.
    ///
    /// # Errors
    /// `Storage` on backend failure.
    pub fn place_of(
        &self,
        id: CompositionId,
    ) -> Result<Option<(OrgId, NamespaceId)>, CompositionError> {
        let place = |row: &Composition| (row.tenant_id, row.namespace_id);
        if let Some(held) = self.pending.read().get(&id) {
            return Ok(Some(place(&held.row)));
        }
        Ok(self.storage.get(id)?.as_ref().map(place))
    }

    /// Atomic volatile create-then-name with an optional S3-style
    /// conditional check. Mirrors [`Self::create_with_name`] —
    /// namespace snapshot, the SAME 256-way name-shard critical
    /// section, identical conditional semantics — except the row +
    /// binding land in the volatile overlay instead of
    /// `put_with_name`.
    ///
    /// The condition is judged on what is stored. A row that is held may still
    /// be refused, and then nothing had the name. Of writers that meet here the
    /// log says who was first.
    ///
    /// # Errors
    ///
    /// Same surface as `create_with_name`: `NamespaceNotFound`,
    /// `ReadOnlyNamespace`, `PreconditionFailed`, `Storage` on the
    /// existing-binding lookup; and `PendingFull` at
    /// `KISEKI_COMPOSITION_PENDING_MAX`.
    #[allow(clippy::too_many_arguments)]
    pub fn create_with_name_volatile(
        &self,
        namespace_id: NamespaceId,
        name: &str,
        cond: Option<&dyn ConditionalCheck>,
        chunks: Vec<ChunkRef>,
        size: u64,
        key: &dyn NameKey,
    ) -> Result<CompositionId, CompositionError> {
        let ns_snap = {
            let nss = self.namespaces.read();
            let ns = nss
                .get(&namespace_id)
                .ok_or(CompositionError::NamespaceNotFound(namespace_id))?;
            if ns.read_only {
                return Err(CompositionError::ReadOnlyNamespace(namespace_id));
            }
            (ns.tenant_id, ns.shard_id)
        };

        let id = CompositionId(uuid::Uuid::new_v4());
        let has_inline_data = chunks.is_empty() && size > 0 && size <= INLINE_DATA_THRESHOLD;
        let comp = Composition {
            id,
            tenant_id: ns_snap.0,
            namespace_id,
            shard_id: ns_snap.1,
            chunks,
            version: 1,
            size,
            has_inline_data,
            content_type: None,
            chunk_plaintext_lens: Vec::new(),
            chunk_locations: Vec::new(),
            node: Node::default(),
            hashed_key: [0; 32],
            refs_in: None,
        };

        // The same lock as `create_with_name`.
        let name = self.seal_name(namespace_id, name, key)?;
        let _g = self.name_locks[name_shard(&name.token)].lock();
        let pending_key = (namespace_id, name.token);
        // Only for a condition: this is a point read on the way to the
        // acknowledgement of every named PUT, in a keyspace that grows (#226).
        if let Some(cond) = cond {
            cond.check(self.storage.name_lookup(namespace_id, &name.token)?)
                .map_err(CompositionError::PreconditionFailed)?;
        }
        self.refuse_directory(namespace_id, &name.token)?;
        // Row before name: whoever finds the name pending finds the row too.
        self.hold(comp)?;
        self.pending_names.write().bind(pending_key, id);
        Ok(id)
    }

    /// Drop a volatile-created row + its name bindings — the rollback
    /// path for a write the log refused. Returns `true` when a pending row
    /// was present; `false` means the hydrator already drained it.
    ///
    /// Name bindings are dropped by `comp_id` only — NOT by name — so
    /// a newer pending bind on the same name (different `comp_id`)
    /// survives (LWW).
    pub fn discard_volatile(&self, id: CompositionId) -> bool {
        let removed = self.pending.write().remove(&id).is_some();
        self.pending_names.write().refused(id);
        self.hydration.notify_applied();
        removed
    }

    /// Hydrator hook: a delta touching `id` just applied durably —
    /// drop the volatile overlay row + its name bindings so the (now
    /// stale) overlay can't shadow later Update/Delete deltas applied
    /// through the storage backend. Same `comp_id`-keyed LWW
    /// semantics as [`Self::discard_volatile`]: a newer pending bind
    /// on the same name survives.
    ///
    /// Called from the hydrator's `with_storage_locked`; it holds no per-id
    /// lock there.
    pub fn drain_pending(&self, id: CompositionId) {
        let _g = self.id_locks[id_shard(id)].lock();
        // The row counts from here on, so what it had does not, whoever has it still.
        if let Some(sent) = self.sent_completions.lock().get_mut(&id) {
            sent.logged = true;
            sent.room.set(0);
        }
        let held = self.pending.write().remove(&id);
        if let Some(room) = held.and_then(|held| held.room) {
            room.set(0);
        }
        self.pending_names.write().stored(id);
        // A `get` may have cached the row it read before the batch.
        self.read_cache.lock().pop(&id);
        self.unmark_deleted(id);
    }

    /// Volatile-overlay size (gauge — rows currently pending durable
    /// materialization by the hydrator).
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.pending.read().len()
    }

    /// How many creates were refused because the overlay was at
    /// `KISEKI_COMPOSITION_PENDING_MAX` (counter).
    #[must_use]
    pub fn pending_overflows(&self) -> u64 {
        self.pending_overflows
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The namespace a multipart upload belongs to (its tenant scopes
    /// the parts' keys, GH #332).
    #[must_use]
    pub fn multipart_namespace(&self, upload_id: &str) -> Option<NamespaceId> {
        self.multiparts.lock().get(upload_id).map(|(_, ns)| *ns)
    }

    /// [`CompositionOps::finalize_multipart`]; `held` keeps the object
    /// pending until the log has it (I-V2).
    ///
    /// # Errors
    /// As `finalize_multipart`; `PendingFull` when `held` at the cap;
    /// `MultipartNotFound` if a completion under another `name` was tried
    /// before: there is no such upload for this one; `MultipartChanged` if
    /// the try it would repeat is not `repeats`, the one the caller settled,
    /// or has been applied since.
    pub fn finalize_upload(
        &self,
        upload_id: &str,
        name: Option<&str>,
        held: bool,
        repeats: Option<PerspectiveSeq>,
    ) -> Result<CompositionId, CompositionError> {
        // Drop the multipart-state lock before calling self.create_with_lens
        // (which takes the storage lock) to keep the critical sections
        // disjoint.
        let (id, chunks, chunk_plaintext_lens, size, ns_id) = {
            let mut multiparts = self.multiparts.lock();
            let (upload, ns_id) = multiparts
                .get_mut(upload_id)
                .ok_or_else(|| CompositionError::MultipartNotFound(upload_id.to_owned()))?;

            let tried = upload.object.as_ref();
            if tried.is_some_and(|(_, tried)| tried.as_deref() != name) {
                return Err(CompositionError::MultipartNotFound(upload_id.to_owned()));
            }
            let last = upload.last_sent().map(|s| s.seq);
            if last != repeats {
                return Err(CompositionError::MultipartChanged(upload_id.to_owned()));
            }
            if !upload.finalize() {
                return Err(CompositionError::MultipartNotFinalized(
                    upload_id.to_owned(),
                ));
            }

            // GH #332: each part carries its chunk's wrapped secret.
            let chunks: Vec<ChunkRef> = upload
                .parts
                .iter()
                .map(|p| ChunkRef::new(p.chunk_id, p.wrapped_secret.clone()))
                .collect();
            // Multipart parts have arbitrary sizes — capture each
            // part's plaintext length so the read path can compute
            // per-chunk file offsets without assuming the regular
            // MAX_PLAINTEXT_PER_CHUNK grid.
            let lens: Vec<u32> = upload
                .parts
                .iter()
                .map(|p| u32::try_from(p.size).unwrap_or(u32::MAX))
                .collect();
            let size = upload.total_size();
            let (id, _) = *upload.object.get_or_insert_with(|| {
                let id = CompositionId(uuid::Uuid::new_v4());
                (id, name.map(str::to_owned))
            });
            (id, chunks, lens, size, *ns_id)
        };

        // Create the composition (I-L5: its parts are durable). The upload
        // was claimed (Finalized) above so a concurrent abort or complete
        // cannot race the create; if the create fails it reopens (#374
        // item 1). On success it stays until the caller, which still
        // reads its parts, retires it (`retire_multipart`).
        let created = {
            // As in `drain_pending`: a row whose delta has been applied is
            // not held again, for nothing would drain it (ADR-047 R3-6).
            let _g = self.id_locks[id_shard(id)].lock();
            if self.is_completion_logged(id) {
                Err(CompositionError::MultipartChanged(upload_id.to_owned()))
            } else {
                self.create_as(held, id, ns_id, chunks, chunk_plaintext_lens, size)
            }
        };
        let mut room = None;
        if let Some((upload, _)) = self.multiparts.lock().get_mut(upload_id) {
            if created.is_err() {
                upload.reopen();
            } else {
                room = Some(Arc::clone(&upload.room));
            }
        }
        // The upload may be gone before the row is stored.
        if let Some(room) = room {
            self.keep_room(id, room);
        }
        created
    }

    /// The parts that a completion under `name` makes the object of, and the
    /// try that it repeats, if there was one. With `listed`, the upload keeps
    /// those only ([`MultipartUpload::choose`]). Both in one step: between
    /// two, another completion could make its own list the last try, and this
    /// one would answer with that object.
    ///
    /// # Errors
    /// `MultipartNotFound` as [`Self::finalize_upload`], and those of `choose`.
    pub fn begin_completion(
        &self,
        upload_id: &str,
        name: Option<&str>,
        listed: Option<&[(u32, ChunkId)]>,
    ) -> Result<(Vec<MultipartPart>, Option<SentCompletion>), CompositionError> {
        let mut multiparts = self.multiparts.lock();
        let upload = multiparts.get_mut(upload_id).map(|(upload, _)| upload);
        let upload =
            upload.ok_or_else(|| CompositionError::MultipartNotFound(upload_id.to_owned()))?;
        let tried = upload.object.as_ref();
        if tried.is_some_and(|(_, tried)| tried.as_deref() != name) {
            return Err(CompositionError::MultipartNotFound(upload_id.to_owned()));
        }
        upload.used = std::time::Instant::now();
        if let Some(listed) = listed {
            upload.choose(listed)?;
        }
        Ok((upload.parts.clone(), upload.last_sent().cloned()))
    }

    /// Start the upload of the object `name`.
    ///
    /// # Errors
    /// `NamespaceNotFound`.
    pub fn start_upload(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        name: &str,
    ) -> Result<String, CompositionError> {
        let id = self.start_multipart(namespace_id)?;
        if let Some((upload, _)) = self.multiparts.lock().get_mut(&id) {
            upload.name = Some(name.to_owned());
            upload.by = Some(who.clone());
        }
        Ok(id)
    }

    /// Whether the upload is there and `who` started it.
    #[must_use]
    pub fn started_upload(&self, who: &Requester, upload_id: &str) -> bool {
        let multiparts = self.multiparts.lock();
        let upload = multiparts.get(upload_id).map(|(upload, _)| upload);
        upload.is_some_and(|u| u.by.as_ref().is_none_or(|by| by.is_who(who)))
    }

    /// What the object of an upload is going to be called.
    #[must_use]
    pub fn upload_name(&self, upload_id: &str) -> Option<String> {
        let multiparts = self.multiparts.lock();
        multiparts.get(upload_id)?.0.name.clone()
    }

    /// What the object of an upload is going to be called, and who started it.
    #[must_use]
    pub fn upload_begun(&self, upload_id: &str) -> Option<(String, Requester)> {
        let multiparts = self.multiparts.lock();
        let (upload, _) = multiparts.get(upload_id)?;
        upload.name.clone().zip(upload.by.clone())
    }

    /// Every try that the log may still take, or has.
    #[must_use]
    pub fn completions_sent(&self, upload_id: &str) -> Vec<SentCompletion> {
        let multiparts = self.multiparts.lock();
        let upload = multiparts.get(upload_id).map(|(upload, _)| upload);
        upload.map(|u| u.sent.clone()).unwrap_or_default()
    }

    /// `intent` is about to be given to the log and creates `object`. From
    /// here on the upload keeps it, whatever the answer (ADR-047 R3-6). It
    /// takes the place of one that a shard refused because it was split.
    pub fn completion_sent(
        &self,
        upload_id: &str,
        object: CompositionId,
        intent: &WriteIntent,
        rights: &RightsNote,
    ) {
        if let Some((upload, _)) = self.multiparts.lock().get_mut(upload_id) {
            let sent = Completion {
                logged: false,
                room: Arc::clone(&upload.room),
            };
            self.sent_completions.lock().insert(object, sent);
            let shard = intent.append.delta.shard_id;
            upload.sent.retain(|s| s.object != object);
            upload.sent.push(SentCompletion {
                bases: self.bases(shard),
                object,
                shard_id: shard,
                seq: intent.perspective_seq,
                intent: Some(intent.clone()),
                rights: rights.clone(),
            });
        }
    }

    /// The log does not have the try that creates `object` and never will:
    /// the next completion is a new write.
    pub fn completion_failed(&self, upload_id: &str, object: CompositionId) {
        if let Some((upload, _)) = self.multiparts.lock().get_mut(upload_id) {
            upload.sent.retain(|s| s.object != object);
            if upload.object.as_ref().is_some_and(|(id, _)| *id == object) {
                upload.object = None;
            }
            self.sent_completions.lock().remove(&object);
        }
    }

    /// Whether this node has applied the Create of a completion's `object`.
    #[must_use]
    pub fn is_completion_logged(&self, object: CompositionId) -> bool {
        let sent = self.sent_completions.lock();
        sent.get(&object).is_some_and(|sent| sent.logged)
    }

    /// Take back [`Self::finalize_upload`] of a held object after the log
    /// refused it: its row and name binding go, and the upload is open again
    /// for a retry or an abort.
    pub fn undo_finalize(&self, upload_id: &str, id: CompositionId) {
        self.discard_volatile(id);
        if let Some((upload, _)) = self.multiparts.lock().get_mut(upload_id) {
            upload.reopen();
        }
    }

    /// Drop an upload that has nothing left to do (#374 item 1: the multipart
    /// map was never pruned). One in another state than `state` is left
    /// alone: another request has it.
    pub fn retire_multipart(&self, upload_id: &str, state: MultipartState) {
        let mut multiparts = self.multiparts.lock();
        if multiparts
            .get(upload_id)
            .is_none_or(|(u, _)| u.state != state)
        {
            return;
        }
        if let Some((upload, _)) = multiparts.remove(upload_id) {
            self.forget_tries(upload);
        }
    }

    fn forget_tries(&self, upload: MultipartUpload) {
        let mut sent = self.sent_completions.lock();
        for try_ in upload.sent {
            sent.remove(&try_.object);
        }
    }

    /// Drop an upload that nobody goes on with, or whose client has done nothing for `idle`. Not
    /// one that is being completed, nor one with a try of its completion that the log may still
    /// take: any but those of `ended`. Until it goes, a try says that a completion is not a new write.
    ///
    /// # Errors
    /// [`CompositionError::MultipartNotFinalized`]: it stays.
    pub fn drop_upload(
        &self,
        upload_id: &str,
        ended: &[CompositionId],
        idle: std::time::Duration,
    ) -> Result<(), CompositionError> {
        let mut multiparts = self.multiparts.lock();
        let (upload, _) = multiparts
            .get_mut(upload_id)
            .ok_or_else(|| CompositionError::MultipartNotFound(upload_id.to_owned()))?;
        if !upload.is_idle_for(idle) || !upload.abort(ended) {
            return Err(CompositionError::MultipartNotFinalized(
                upload_id.to_owned(),
            ));
        }
        if let Some((upload, _)) = multiparts.remove(upload_id) {
            self.forget_tries(upload);
        }
        Ok(())
    }

    /// Count the time until now as time in which the clients of all uploads went on.
    pub fn uploads_go_on(&self) {
        for (upload, _) in self.multiparts.lock().values_mut() {
            upload.used = std::time::Instant::now();
        }
    }

    /// The uploads for which their clients have done nothing for so long, and that are not being
    /// completed.
    #[must_use]
    pub fn idle_uploads(&self, at_least: std::time::Duration) -> Vec<String> {
        let multiparts = self.multiparts.lock();
        let idle = multiparts.iter();
        let idle = idle.filter(|(_, (upload, _))| upload.is_idle_for(at_least));
        idle.map(|(id, _)| id.clone()).collect()
    }

    /// The chunks of all parts of uploads that go on here. No row names them yet.
    #[must_use]
    pub fn open_parts(&self) -> Vec<ChunkId> {
        let multiparts = self.multiparts.lock();
        let parts = multiparts.values().flat_map(|(upload, _)| &upload.parts);
        parts.map(|part| part.chunk_id).collect()
    }

    /// Return a snapshot of the parts uploaded for a multipart
    /// upload. Returns an empty Vec if the upload doesn't exist.
    /// Used by `complete_multipart` to build the `new_chunks` list
    /// for the Raft Create-delta.
    #[must_use]
    pub fn multipart_parts(&self, upload_id: &str) -> Vec<crate::multipart::MultipartPart> {
        self.multiparts
            .lock()
            .get(upload_id)
            .map(|(u, _)| u.parts.clone())
            .unwrap_or_default()
    }

    /// Apply a leader-emitted Update delta to a follower's local store
    /// (Phase 17 item 1).
    ///
    /// Replaces the composition's chunks + size and bumps `version`.
    /// Idempotent: if the composition already has these exact chunks
    /// and size, this is a no-op (don't double-bump version on
    /// re-applied deltas).
    ///
    /// # Errors
    ///
    /// Returns `CompositionError::CompositionNotFound` if the
    /// composition isn't present locally — Phase 16f's hydrator
    /// applies deltas in sequence order, so a follower seeing an
    /// Update with no prior Create indicates either a missing Create
    /// (data-loss bug) or a hydrator that started past the Create's
    /// sequence (operator error). Both should surface, not silently
    /// swallow.
    pub fn update_at(
        &self,
        comp_id: CompositionId,
        chunks: Vec<ChunkRef>,
        size: u64,
    ) -> Result<(), CompositionError> {
        let _g = self.id_locks[id_shard(comp_id)].lock();
        let mut comp = self
            .storage
            .get(comp_id)?
            .ok_or(CompositionError::CompositionNotFound(comp_id))?;
        if comp.chunks == chunks && comp.size == size {
            return Ok(()); // already at target state — idempotent
        }
        comp.chunks = chunks;
        comp.size = size;
        comp.version += 1;
        comp.has_inline_data =
            comp.chunks.is_empty() && comp.size > 0 && comp.size <= INLINE_DATA_THRESHOLD;
        self.storage.put(comp)?;
        self.read_cache.lock().pop(&comp_id);
        Ok(())
    }

    /// Apply a leader-emitted Delete delta to a follower's local store
    /// (Phase 17 item 1).
    ///
    /// Removes the composition. Idempotent: if the composition is
    /// already absent (e.g. delta re-applied, or follower missed the
    /// Create somehow), returns `Ok(())`. Chunk refcount management
    /// is the leader's responsibility via `decrement_chunk_refcount`
    /// on the per-shard Raft state machine (Phase 16c); the follower
    /// just drops the composition record.
    ///
    /// # Errors
    ///
    /// Returns `CompositionError::Storage` on backend failure.
    pub fn delete_at(&self, comp_id: CompositionId) -> Result<(), CompositionError> {
        let _g = self.id_locks[id_shard(comp_id)].lock();
        self.storage.remove(comp_id)?;
        self.read_cache.lock().pop(&comp_id);
        Ok(())
    }
}

impl Default for CompositionStore {
    fn default() -> Self {
        Self::new()
    }
}

impl CompositionOps for CompositionStore {
    fn create(
        &self,
        namespace_id: NamespaceId,
        chunks: Vec<ChunkRef>,
        size: u64,
    ) -> Result<CompositionId, CompositionError> {
        // Snapshot namespace metadata under the read lock without
        // holding it across the storage write.
        let ns_snap = {
            let nss = self.namespaces.read();
            let ns = nss
                .get(&namespace_id)
                .ok_or(CompositionError::NamespaceNotFound(namespace_id))?;
            if ns.read_only {
                return Err(CompositionError::ReadOnlyNamespace(namespace_id));
            }
            (ns.tenant_id, ns.shard_id)
        };

        let id = CompositionId(uuid::Uuid::new_v4());
        let has_inline_data = chunks.is_empty() && size > 0 && size <= INLINE_DATA_THRESHOLD;
        let comp = Composition {
            id,
            tenant_id: ns_snap.0,
            namespace_id,
            shard_id: ns_snap.1,
            chunks,
            version: 1,
            size,
            has_inline_data,
            content_type: None,
            chunk_plaintext_lens: Vec::new(),
            chunk_locations: Vec::new(),
            node: Node::default(),
            hashed_key: [0; 32],
            refs_in: None,
        };
        self.storage.put(comp)?;
        Ok(id)
    }

    fn get(&self, id: CompositionId) -> Result<Composition, CompositionError> {
        // Cache hit: cheap path, returns owned clone of the cached
        // value. `LruCache::get` updates recency, so the lock here is
        // a write-style lock — that's fine, this critical section
        // holds nothing else.
        if let Some(hit) = self.read_cache.lock().get(&id).cloned() {
            return Ok(hit);
        }
        // Miss: take the per-id shard lock so we don't race with a
        // concurrent mutation on this same id. The shard lock plays
        // the same lock-ordering role the old global storage Mutex
        // did — any mutation that committed before we acquire it is
        // observable by the storage read below; any mutation
        // queued after waits.
        let _g = self.id_locks[id_shard(id)].lock();
        let comp = self.storage.get(id)?;
        if let Some(ref c) = comp {
            self.read_cache.lock().put(id, c.clone());
        }
        comp.ok_or(CompositionError::CompositionNotFound(id))
    }

    fn update(
        &self,
        id: CompositionId,
        chunks: Vec<ChunkRef>,
        size: u64,
    ) -> Result<u64, CompositionError> {
        let _g = self.id_locks[id_shard(id)].lock();
        // P4 (#226): RMW on a volatile row mutates the overlay in
        // place — a storage-only read would 404 a fresh async object
        // within the hydration lag window. The Update delta the
        // caller emits converges the durable state after the Create
        // delta materializes (deltas apply in sequence order).
        if let Some(Held { row: comp, .. }) = self.pending.write().get_mut(&id) {
            comp.version += 1;
            comp.chunks.clone_from(&chunks);
            comp.size = size;
            return Ok(comp.version);
        }
        let mut comp = self
            .storage
            .get(id)?
            .ok_or(CompositionError::CompositionNotFound(id))?;
        comp.version += 1;
        comp.chunks.clone_from(&chunks);
        comp.size = size;
        let version = comp.version;
        self.storage.put(comp)?;
        // Drop the cache entry while still holding the per-id shard
        // lock so any concurrent reader either sees the new value
        // via the storage backend or waits on the same shard lock.
        self.read_cache.lock().pop(&id);
        Ok(version)
    }

    fn delete(&self, id: CompositionId) -> Result<DeleteResult, CompositionError> {
        let _g = self.id_locks[id_shard(id)].lock();
        // P4 (#226): a held row is deleted like a stored one; the durable
        // state converges when the Delete delta applies after the Create.
        // A row can be held and stored at once, between the hydrator's
        // commit and its drain: both go here, or a second delete would
        // release the chunks again.
        let held = {
            let mut pend = self.pending.write();
            if let Some(Held { row, .. }) = pend.get_mut(&id) {
                if self.is_versioned(row.namespace_id) {
                    row.version += 1;
                    return Ok(DeleteResult::DeleteMarker);
                }
            }
            pend.remove(&id)
        };
        if let Some(Held { row, .. }) = held {
            self.pending_names.write().refused(id);
            if self.storage.get(id)?.is_none() {
                return Ok(DeleteResult::Removed(chunk_ids(&row.chunks)));
            }
        }
        let mut comp = self
            .storage
            .get(id)?
            .ok_or(CompositionError::CompositionNotFound(id))?;

        if self.is_versioned(comp.namespace_id) {
            // Versioned delete: keep all versions, just bump version as
            // a tombstone marker. Chunk refcounts are NOT decremented.
            comp.version += 1;
            self.storage.put(comp)?;
            self.read_cache.lock().pop(&id);
            Ok(DeleteResult::DeleteMarker)
        } else {
            self.storage.remove(id)?;
            self.read_cache.lock().pop(&id);
            Ok(DeleteResult::Removed(chunk_ids(&comp.chunks)))
        }
    }

    fn rename(
        &self,
        id: CompositionId,
        target_namespace: NamespaceId,
    ) -> Result<(), CompositionError> {
        let target_shard = self
            .namespaces
            .read()
            .get(&target_namespace)
            .map(|n| n.shard_id)
            .ok_or(CompositionError::NamespaceNotFound(target_namespace))?;

        let _g = self.id_locks[id_shard(id)].lock();
        // P4 (#226): rename of a fresh (volatile) row mutates the
        // overlay in place — same I-L8 cross-shard check as the
        // durable path.
        {
            let mut pend = self.pending.write();
            if let Some(Held { row: comp, .. }) = pend.get_mut(&id) {
                if crosses_shard_consensus_domain(comp.shard_id, target_shard) {
                    return Err(CompositionError::CrossShardRename(
                        comp.shard_id,
                        target_shard,
                    ));
                }
                comp.namespace_id = target_namespace;
                return Ok(());
            }
        }
        let mut comp = self
            .storage
            .get(id)?
            .ok_or(CompositionError::CompositionNotFound(id))?;

        // I-L8: cross-shard rename → EXDEV.
        if crosses_shard_consensus_domain(comp.shard_id, target_shard) {
            return Err(CompositionError::CrossShardRename(
                comp.shard_id,
                target_shard,
            ));
        }

        comp.namespace_id = target_namespace;
        self.storage.put(comp)?;
        self.read_cache.lock().pop(&id);
        Ok(())
    }

    fn start_multipart(&self, namespace_id: NamespaceId) -> Result<String, CompositionError> {
        let namespace = self.namespaces.read().get(&namespace_id).cloned();
        let namespace = namespace.ok_or(CompositionError::NamespaceNotFound(namespace_id))?;
        let parts = self.rooms.for_parts(namespace.tenant_id, namespace_id);
        let upload_id = uuid::Uuid::new_v4().to_string();
        self.multiparts.lock().insert(
            upload_id.clone(),
            (MultipartUpload::new(upload_id.clone(), parts), namespace_id),
        );
        Ok(upload_id)
    }

    fn upload_part(
        &self,
        upload_id: &str,
        part_number: u32,
        chunk: ChunkRef,
        size: u64,
    ) -> Result<(), CompositionError> {
        let mut multiparts = self.multiparts.lock();
        let (upload, _ns_id) = multiparts
            .get_mut(upload_id)
            .ok_or_else(|| CompositionError::MultipartNotFound(upload_id.to_owned()))?;

        if !upload.add_part(crate::multipart::MultipartPart {
            part_number,
            chunk_id: chunk.chunk_id,
            wrapped_secret: chunk.wrapped_secret,
            size,
        }) {
            return Err(CompositionError::MultipartNotFinalized(
                upload_id.to_owned(),
            ));
        }
        Ok(())
    }

    fn abort_multipart(&self, upload_id: &str) -> Result<(), CompositionError> {
        self.drop_upload(upload_id, &[], std::time::Duration::ZERO)
    }

    fn finalize_multipart(&self, upload_id: &str) -> Result<CompositionId, CompositionError> {
        self.finalize_upload(upload_id, None, false, None)
    }
}

/// The chunk ids of a composition's references: refcounting and GC key
/// on the id alone (ADR-003 Rev 2).
fn chunk_ids(refs: &[ChunkRef]) -> Vec<ChunkId> {
    refs.iter().map(|r| r.chunk_id).collect()
}

/// Compute the hashed key for a composition — deterministic routing key.
///
/// Uses UUID v5 (SHA-1 based, deterministic) of `namespace_id` || `composition_id`.
/// Stable across restarts (PIPE-ADV-3).
#[must_use]
pub fn composition_hash_key(ns: NamespaceId, comp: CompositionId) -> [u8; 32] {
    let combined = uuid::Uuid::new_v5(&ns.0, comp.0.as_bytes());
    let mut buf = [0u8; 32];
    buf[..16].copy_from_slice(combined.as_bytes());
    // Mirror to fill 32 bytes deterministically.
    buf[16..32].copy_from_slice(combined.as_bytes());
    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::naming::testing::{key, token};

    /// The Content-Type of `comp`, opened.
    fn opened(comp: &Composition) -> Option<String> {
        use crate::naming::NameKey as _;
        let sealed = comp.content_type.as_ref()?;
        Some(key().open_attribute(comp.id, sealed).unwrap())
    }

    fn test_tenant() -> OrgId {
        OrgId(uuid::Uuid::from_u128(100))
    }

    fn test_shard() -> ShardId {
        ShardId(uuid::Uuid::from_u128(1))
    }

    fn make_ns(id: u128, tenant: OrgId, shard: ShardId) -> Namespace {
        Namespace {
            id: NamespaceId(uuid::Uuid::from_u128(id)),
            tenant_id: tenant,
            shard_id: shard,
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),
            size_band_pools: crate::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        }
    }

    fn setup() -> CompositionStore {
        let store = CompositionStore::new();
        store.add_namespace(make_ns(10, test_tenant(), test_shard()));
        store
    }

    fn test_ns() -> NamespaceId {
        NamespaceId(uuid::Uuid::from_u128(10))
    }

    #[test]
    fn create_and_get() {
        let store = setup();
        let id = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0x01; 32],
                ))],
                1024,
            )
            .unwrap();

        let comp = store.get(id).unwrap();
        assert_eq!(comp.tenant_id, test_tenant());
        assert_eq!(comp.chunks.len(), 1);
        assert_eq!(comp.size, 1024);
    }

    #[test]
    fn delete_removes_composition() {
        let store = setup();
        let id = store.create(test_ns(), vec![], 0).unwrap();
        let result = store.delete(id).unwrap();
        assert!(matches!(result, DeleteResult::Removed(_)));
        assert!(store.get(id).is_err());
    }

    #[test]
    fn cross_shard_rename_returns_exdev() {
        let store = setup();
        store.add_namespace(make_ns(
            20,
            test_tenant(),
            ShardId(uuid::Uuid::from_u128(2)),
        ));

        let id = store.create(test_ns(), vec![], 0).unwrap();
        let result = store.rename(id, NamespaceId(uuid::Uuid::from_u128(20)));
        assert!(matches!(
            result,
            Err(CompositionError::CrossShardRename(_, _))
        ));
    }

    /// I-L8 discriminator for the kernel wiring, not just for the rule.
    ///
    /// `is_cross_shard_exdev` takes the two shard UUIDs as four `u64`s, so a
    /// wiring that passed only one half -- or swapped hi and lo -- would
    /// still pass `cross_shard_rename_returns_exdev` above, whose shard ids
    /// (1 and 2) differ in the low half. These two cases differ in exactly
    /// one half each, so either mistake reds one of them.
    #[test]
    fn scenario_cross_shard_rename_detects_a_high_half_only_difference() {
        let store = CompositionStore::new();
        // Source shard and destination shard share their low 64 bits.
        let src = ShardId(uuid::Uuid::from_u64_pair(1, 0xFEED));
        let dst = ShardId(uuid::Uuid::from_u64_pair(2, 0xFEED));
        store.add_namespace(make_ns(10, test_tenant(), src));
        store.add_namespace(make_ns(20, test_tenant(), dst));

        let id = store.create(test_ns(), vec![], 0).unwrap();
        let result = store.rename(id, NamespaceId(uuid::Uuid::from_u128(20)));
        assert!(
            matches!(result, Err(CompositionError::CrossShardRename(_, _))),
            "shards differing only in the high 64 bits are still distinct \
             consensus domains; got {result:?}",
        );
    }

    #[test]
    fn scenario_cross_shard_rename_detects_a_low_half_only_difference() {
        let store = CompositionStore::new();
        // This time the high halves match.
        let src = ShardId(uuid::Uuid::from_u64_pair(0xFEED, 1));
        let dst = ShardId(uuid::Uuid::from_u64_pair(0xFEED, 2));
        store.add_namespace(make_ns(10, test_tenant(), src));
        store.add_namespace(make_ns(20, test_tenant(), dst));

        let id = store.create(test_ns(), vec![], 0).unwrap();
        // Take the durable arm of `rename`, not the volatile overlay arm:
        // both compare shards and both must apply the rule.
        store.drain_pending(id);
        let result = store.rename(id, NamespaceId(uuid::Uuid::from_u128(20)));
        assert!(
            matches!(result, Err(CompositionError::CrossShardRename(_, _))),
            "the durable rename path must refuse a cross-shard rename too; \
             got {result:?}",
        );
    }

    /// The same-shard case on the durable arm. Without this, a check that
    /// refuses *every* rename would pass both cases above.
    #[test]
    fn scenario_same_shard_rename_succeeds_on_the_durable_path() {
        let store = setup();
        store.add_namespace(make_ns(11, test_tenant(), test_shard()));

        let id = store.create(test_ns(), vec![], 0).unwrap();
        store.drain_pending(id);
        let result = store.rename(id, NamespaceId(uuid::Uuid::from_u128(11)));
        assert!(
            result.is_ok(),
            "a rename within one shard must succeed on the durable path; \
             got {result:?}",
        );
    }

    #[test]
    fn same_shard_rename_succeeds() {
        let store = setup();
        store.add_namespace(make_ns(11, test_tenant(), test_shard()));

        let id = store.create(test_ns(), vec![], 0).unwrap();
        let result = store.rename(id, NamespaceId(uuid::Uuid::from_u128(11)));
        assert!(result.is_ok());
    }

    #[test]
    fn read_only_namespace_rejects_create() {
        let store = CompositionStore::new();
        let mut ns = make_ns(10, test_tenant(), test_shard());
        ns.read_only = true;
        store.add_namespace(ns);

        let result = store.create(test_ns(), vec![], 0);
        assert!(matches!(
            result,
            Err(CompositionError::ReadOnlyNamespace(_))
        ));
    }

    /// F-D7: an upload that its client gave up without a word goes, one that goes on stays.
    #[test]
    fn an_idle_upload_is_dropped_and_one_in_use_is_not() {
        use std::time::Duration;
        const IDLE: Duration = Duration::from_millis(300);
        let store = setup();
        let start = || store.start_multipart(test_ns()).unwrap();
        let [idle, fed, tried, ending] = [start(), start(), start(), start()];
        let part = |upload: &str, n: u8| {
            let chunk = ChunkRef::new(ChunkId([n; 32]), Vec::new());
            store.upload_part(upload, u32::from(n), chunk, 1)
        };
        for upload in [&idle, &fed, &tried, &ending] {
            part(upload, 1).unwrap();
        }
        // Its completion is under way, however long it takes.
        store.finalize_multipart(&ending).unwrap();
        let drop_idle = || {
            let mut ids = store.idle_uploads(IDLE);
            ids.retain(|id| store.drop_upload(id, &[], IDLE).is_ok());
            ids
        };
        assert_eq!(drop_idle(), [] as [String; 0]);
        std::thread::sleep(IDLE);
        part(&fed, 2).unwrap();
        store.begin_completion(&tried, None, None).unwrap();
        assert!(store.drop_upload(&fed, &[], IDLE).is_err());
        let dropped = drop_idle();
        assert_eq!(dropped, std::slice::from_ref(&idle));
        assert_eq!(store.open_parts().len(), 4);
        assert!(matches!(
            part(&idle, 2),
            Err(CompositionError::MultipartNotFound(_))
        ));
    }

    #[test]
    fn multipart_lifecycle() {
        let store = setup();
        let upload_id = store
            .start_multipart(test_ns())
            .unwrap_or_else(|_| unreachable!());

        // Add parts directly to the multipart. Scope the lock so it
        // drops before `finalize_multipart` re-acquires it —
        // `parking_lot::Mutex` is non-reentrant; holding it across
        // the call would deadlock.
        {
            let mut multiparts = store.multiparts.lock();
            if let Some((upload, _)) = multiparts.get_mut(&upload_id) {
                upload.add_part(crate::multipart::MultipartPart {
                    part_number: 1,
                    chunk_id: ChunkId([0x01; 32]),
                    wrapped_secret: Vec::new(),
                    size: 512,
                });
                upload.add_part(crate::multipart::MultipartPart {
                    part_number: 2,
                    chunk_id: ChunkId([0x02; 32]),
                    wrapped_secret: Vec::new(),
                    size: 512,
                });
            }
        }

        let comp_id = store
            .finalize_multipart(&upload_id)
            .unwrap_or_else(|_| unreachable!());

        let comp = store.get(comp_id).unwrap_or_else(|_| unreachable!());
        assert_eq!(comp.chunks.len(), 2);
        assert_eq!(comp.size, 1024);
    }

    /// #374 item 1: a finalize whose create fails must not leave the
    /// upload stuck `Finalized` with no composition. It returns to
    /// `InProgress` (retry or abort both work), and a successful
    /// completion retires the upload id.
    #[test]
    fn a_failed_finalize_reopens_the_upload_and_success_retires_it() {
        let store = setup();
        let upload_id = store
            .start_multipart(test_ns())
            .unwrap_or_else(|_| unreachable!());
        {
            let mut multiparts = store.multiparts.lock();
            if let Some((upload, _)) = multiparts.get_mut(&upload_id) {
                upload.add_part(crate::multipart::MultipartPart {
                    part_number: 1,
                    chunk_id: ChunkId([0x03; 32]),
                    wrapped_secret: Vec::new(),
                    size: 512,
                });
            }
        }

        let mut ro = store.namespace(test_ns()).unwrap_or_else(|| unreachable!());
        ro.read_only = true;
        store.add_namespace(ro.clone());
        assert!(
            store.finalize_multipart(&upload_id).is_err(),
            "create into a read-only namespace fails"
        );
        let state = store
            .multiparts
            .lock()
            .get(&upload_id)
            .map(|(u, _)| u.state);
        assert_eq!(
            state,
            Some(crate::multipart::MultipartState::InProgress),
            "a failed finalize must reopen the upload"
        );

        ro.read_only = false;
        store.add_namespace(ro);
        let comp_id = store
            .finalize_multipart(&upload_id)
            .unwrap_or_else(|_| unreachable!());
        assert!(store.get(comp_id).is_ok());
        assert_eq!(
            store.multipart_parts(&upload_id).len(),
            1,
            "the caller still reads the parts after finalize"
        );
        store.retire_multipart(&upload_id, MultipartState::Finalized);
        assert!(
            store.multipart_namespace(&upload_id).is_none(),
            "a completed upload id is retired"
        );
    }

    /// ADR-047 R3-6: the hydrator applies a completion's first try just before
    /// the second one holds the row again. Nothing would drain that row.
    #[test]
    fn a_completion_that_was_applied_is_not_held_again() {
        let store = setup();
        let upload = store.start_multipart(test_ns()).unwrap();
        let id = store
            .finalize_upload(&upload, Some("a"), true, None)
            .unwrap();
        let intent = crate::log_bridge::any_intent();
        let seq = Some(intent.perspective_seq);
        store.completion_sent(&upload, id, &intent, &RightsNote::default());
        store.undo_finalize(&upload, id);
        store.drain_pending(id);
        assert!(matches!(
            store.finalize_upload(&upload, Some("a"), true, seq),
            Err(CompositionError::MultipartChanged(_))
        ));
        assert_eq!(store.pending_len(), 0);
        let (_, tried) = store.begin_completion(&upload, Some("a"), None).unwrap();
        assert_eq!(tried.unwrap().object, id, "the upload is open again");
    }

    /// The object of a try has the parts of that try. A completion that lists
    /// others does not get it for an answer, and one under another name does
    /// not take parts away.
    #[test]
    fn a_completion_repeats_a_try_only_if_it_lists_the_same_parts() {
        let store = setup();
        let upload = store.start_multipart(test_ns()).unwrap();
        let chunk = |n: u8| ChunkId([n; 32]);
        for n in [1, 2] {
            let part = ChunkRef::without_secret(chunk(n));
            store.upload_part(&upload, n.into(), part, 5).unwrap();
        }
        let both = [(1, chunk(1)), (2, chunk(2))];
        let begin = |name, listed: &[_]| {
            let begun = store.begin_completion(&upload, Some(name), Some(listed));
            begun.map(|(parts, tried)| (parts.len(), tried.map(|t| t.object)))
        };
        assert_eq!(begin("a", &both).unwrap(), (2, None));
        let id = store.finalize_upload(&upload, Some("a"), true, None);
        let id = id.unwrap();
        // Another has it now, and it has other parts than these.
        let busy = begin("a", &both[..1]);
        assert!(matches!(
            busy,
            Err(CompositionError::MultipartNotFinalized(_))
        ));
        store.completion_sent(
            &upload,
            id,
            &crate::log_bridge::any_intent(),
            &RightsNote::default(),
        );
        store.undo_finalize(&upload, id);
        let other = begin("b", &both[..1]);
        assert!(matches!(other, Err(CompositionError::MultipartNotFound(_))));
        assert_eq!(begin("a", &both).unwrap(), (2, Some(id)));
        assert_eq!(begin("a", &both[..1]).unwrap(), (1, None));
        assert!(matches!(
            begin("a", &both),
            Err(CompositionError::PartNotFound(2))
        ));
    }

    /// ADR-047 R3-6: between settling the try before it and holding the row, a
    /// completion asks other nodes. If the upload changed meanwhile, it does
    /// not go on: it would send the object of another try under a new
    /// sequence, or the old parts under a new object.
    #[test]
    fn a_completion_does_not_go_on_with_an_upload_that_changed() {
        let store = setup();
        let upload = store.start_multipart(test_ns()).unwrap();
        let finalize = |repeats| store.finalize_upload(&upload, Some("a"), true, repeats);
        let changed = |r| matches!(r, Err(CompositionError::MultipartChanged(_)));
        // Two settle an upload that was not tried. One is sent and refused.
        let id = finalize(None).unwrap();
        let intent = crate::log_bridge::any_intent();
        let seq = Some(intent.perspective_seq);
        store.completion_sent(&upload, id, &intent, &RightsNote::default());
        store.undo_finalize(&upload, id);
        assert!(changed(finalize(None)));

        // One settles as its repetition, and a part arrives.
        let chunk = ChunkRef::without_secret(ChunkId([1; 32]));
        store.upload_part(&upload, 1, chunk, 5).unwrap();
        assert!(changed(finalize(seq)));
        assert_eq!(store.pending_len(), 0);
        assert_ne!(finalize(None).unwrap(), id);
    }

    /// An upload whose completion another request is about to hold is not
    /// taken away from it.
    #[test]
    fn a_claimed_upload_is_retired_only_by_its_own_completion() {
        let store = setup();
        let upload = store.start_multipart(test_ns()).unwrap();
        store.finalize_upload(&upload, None, true, None).unwrap();
        store.retire_multipart(&upload, MultipartState::InProgress);
        assert!(store.multipart_namespace(&upload).is_some());
        store.retire_multipart(&upload, MultipartState::Finalized);
        assert!(store.multipart_namespace(&upload).is_none());
    }

    #[test]
    fn versioning() {
        let store = setup();
        let id = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0x01; 32],
                ))],
                100,
            )
            .unwrap_or_else(|_| unreachable!());

        assert_eq!(store.get(id).unwrap_or_else(|_| unreachable!()).version, 1);

        let v2 = store
            .update(
                id,
                vec![
                    kiseki_common::ids::ChunkRef::without_secret(ChunkId([0x02; 32])),
                    kiseki_common::ids::ChunkRef::without_secret(ChunkId([0x03; 32])),
                ],
                200,
            )
            .unwrap_or_else(|_| unreachable!());
        assert_eq!(v2, 2);

        let comp = store.get(id).unwrap_or_else(|_| unreachable!());
        assert_eq!(comp.version, 2);
        assert_eq!(comp.chunks.len(), 2);
        assert_eq!(comp.size, 200);
    }

    #[test]
    fn composition_belongs_to_one_tenant_ix1() {
        let store = setup();
        let id = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0xaa; 32],
                ))],
                512,
            )
            .unwrap_or_else(|_| unreachable!());

        let comp = store.get(id).unwrap_or_else(|_| unreachable!());
        // I-X1: composition is owned by the namespace's tenant.
        assert_eq!(comp.tenant_id, test_tenant());
        assert_eq!(comp.namespace_id, test_ns());
    }

    #[test]
    fn namespace_not_found_returns_error() {
        let store = CompositionStore::new();
        let bogus_ns = NamespaceId(uuid::Uuid::from_u128(999));
        let result = store.create(bogus_ns, vec![], 0);
        assert!(matches!(
            result,
            Err(CompositionError::NamespaceNotFound(_))
        ));
    }

    #[test]
    fn list_compositions_in_namespace() {
        let store = setup();

        let id1 = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0x01; 32],
                ))],
                100,
            )
            .unwrap_or_else(|_| unreachable!());
        let id2 = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0x02; 32],
                ))],
                200,
            )
            .unwrap_or_else(|_| unreachable!());
        let id3 = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0x03; 32],
                ))],
                300,
            )
            .unwrap_or_else(|_| unreachable!());

        let listed = store.list_by_namespace(test_ns()).unwrap();
        assert_eq!(listed.len(), 3);

        let listed_ids: Vec<CompositionId> = listed.iter().map(|c| c.id).collect();
        assert!(listed_ids.contains(&id1));
        assert!(listed_ids.contains(&id2));
        assert!(listed_ids.contains(&id3));
    }

    #[test]
    fn count_tracks_compositions() {
        let store = setup();
        assert_eq!(store.count().unwrap(), 0);

        store
            .create(test_ns(), vec![], 0)
            .unwrap_or_else(|_| unreachable!());
        assert_eq!(store.count().unwrap(), 1);

        let id2 = store
            .create(test_ns(), vec![], 0)
            .unwrap_or_else(|_| unreachable!());
        assert_eq!(store.count().unwrap(), 2);

        let _ = store.delete(id2).unwrap_or_else(|_| unreachable!());
        assert_eq!(store.count().unwrap(), 1);
    }

    // ===================================================================
    // Composition-feature @unit scenario tests
    // ===================================================================

    // --- Scenario: Create a new file composition via protocol gateway ---
    #[test]
    fn create_composition_returns_chunk_ids_for_refcount() {
        let store = setup();
        let c1 = ChunkId([0x01; 32]);
        let c2 = ChunkId([0x02; 32]);
        let id = store
            .create(
                test_ns(),
                vec![
                    kiseki_common::ids::ChunkRef::without_secret(c1),
                    kiseki_common::ids::ChunkRef::without_secret(c2),
                ],
                2048,
            )
            .unwrap();
        let comp = store.get(id).unwrap();

        // Composition references chunks that the caller would pass to
        // ChunkStore for refcount tracking.
        assert_eq!(
            comp.chunks,
            vec![
                kiseki_common::ids::ChunkRef::without_secret(c1),
                kiseki_common::ids::ChunkRef::without_secret(c2)
            ]
        );
        assert_eq!(comp.shard_id, test_shard());
        assert_eq!(comp.version, 1);
        assert!(!comp.has_inline_data);
    }

    // --- Scenario: Create a small file with inline data ---
    #[test]
    fn create_small_file_sets_inline_data_flag() {
        let store = setup();
        // 512 bytes, no chunk IDs — data would be inline in the delta payload.
        let id = store.create(test_ns(), vec![], 512).unwrap();
        let comp = store.get(id).unwrap();

        assert!(comp.has_inline_data);
        assert_eq!(comp.chunks, [] as [ChunkRef; 0]);
        assert_eq!(comp.size, 512);
    }

    #[test]
    fn create_above_threshold_not_inline() {
        let store = setup();
        // 8192 bytes with a chunk ref — not inline.
        let id = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0xaa; 32],
                ))],
                8192,
            )
            .unwrap();
        let comp = store.get(id).unwrap();
        assert!(!comp.has_inline_data);
    }

    #[test]
    fn create_zero_size_not_inline() {
        let store = setup();
        // Empty file (size 0, no chunks) — not inline (nothing to inline).
        let id = store.create(test_ns(), vec![], 0).unwrap();
        let comp = store.get(id).unwrap();
        assert!(!comp.has_inline_data);
    }

    // --- Scenario: Append data to an existing composition ---
    #[test]
    fn append_extends_chunk_list() {
        let store = setup();
        let c1 = ChunkId([0x01; 32]);
        let c2 = ChunkId([0x02; 32]);
        let id = store
            .create(
                test_ns(),
                vec![
                    kiseki_common::ids::ChunkRef::without_secret(c1),
                    kiseki_common::ids::ChunkRef::without_secret(c2),
                ],
                128 * 1024 * 1024,
            )
            .unwrap();

        let c3 = ChunkId([0x03; 32]);
        let c4 = ChunkId([0x04; 32]);
        let v2 = store
            .update(
                id,
                vec![
                    kiseki_common::ids::ChunkRef::without_secret(c1),
                    kiseki_common::ids::ChunkRef::without_secret(c2),
                    kiseki_common::ids::ChunkRef::without_secret(c3),
                    kiseki_common::ids::ChunkRef::without_secret(c4),
                ],
                256 * 1024 * 1024,
            )
            .unwrap();
        assert_eq!(v2, 2);

        let comp = store.get(id).unwrap();
        assert_eq!(
            comp.chunks,
            vec![
                kiseki_common::ids::ChunkRef::without_secret(c1),
                kiseki_common::ids::ChunkRef::without_secret(c2),
                kiseki_common::ids::ChunkRef::without_secret(c3),
                kiseki_common::ids::ChunkRef::without_secret(c4)
            ]
        );
    }

    // --- Scenario: Overwrite a byte range in a composition ---
    #[test]
    fn overwrite_replaces_chunk_in_list() {
        let store = setup();
        let c1 = ChunkId([0x01; 32]);
        let c2 = ChunkId([0x02; 32]);
        let c3 = ChunkId([0x03; 32]);
        let id = store
            .create(
                test_ns(),
                vec![
                    kiseki_common::ids::ChunkRef::without_secret(c1),
                    kiseki_common::ids::ChunkRef::without_secret(c2),
                    kiseki_common::ids::ChunkRef::without_secret(c3),
                ],
                192 * 1024 * 1024,
            )
            .unwrap();

        // Replace c2 with c2_prime (byte-range overwrite of second chunk).
        let c2_prime = ChunkId([0x22; 32]);
        let v2 = store
            .update(
                id,
                vec![
                    kiseki_common::ids::ChunkRef::without_secret(c1),
                    kiseki_common::ids::ChunkRef::without_secret(c2_prime),
                    kiseki_common::ids::ChunkRef::without_secret(c3),
                ],
                192 * 1024 * 1024,
            )
            .unwrap();
        assert_eq!(v2, 2);

        let comp = store.get(id).unwrap();
        assert_eq!(
            comp.chunks,
            vec![
                kiseki_common::ids::ChunkRef::without_secret(c1),
                kiseki_common::ids::ChunkRef::without_secret(c2_prime),
                kiseki_common::ids::ChunkRef::without_secret(c3)
            ]
        );
        // c2 is no longer referenced — caller decrements its refcount.
        assert!(!comp.chunks.iter().any(|r| r.chunk_id == c2));
    }

    // --- Scenario: S3 multipart upload (I-L5) ---
    #[test]
    fn multipart_not_visible_before_finalize_il5() {
        let store = setup();
        let upload_id = store.start_multipart(test_ns()).unwrap();

        store
            .upload_part(
                &upload_id,
                1,
                ChunkRef::without_secret(ChunkId([0x10; 32])),
                1024,
            )
            .unwrap();
        store
            .upload_part(
                &upload_id,
                2,
                ChunkRef::without_secret(ChunkId([0x11; 32])),
                1024,
            )
            .unwrap();
        store
            .upload_part(
                &upload_id,
                3,
                ChunkRef::without_secret(ChunkId([0x12; 32])),
                1024,
            )
            .unwrap();

        // Before finalize: no composition exists for these parts (I-L5).
        assert_eq!(store.count().unwrap(), 0);

        let comp_id = store.finalize_multipart(&upload_id).unwrap();
        let comp = store.get(comp_id).unwrap();
        assert_eq!(comp.chunks.len(), 3);
        assert_eq!(comp.size, 3072);
    }

    // --- Scenario: Multipart upload aborted ---
    #[test]
    fn multipart_abort_no_composition_created() {
        let store = setup();
        let upload_id = store.start_multipart(test_ns()).unwrap();

        store
            .upload_part(
                &upload_id,
                1,
                ChunkRef::without_secret(ChunkId([0x10; 32])),
                1024,
            )
            .unwrap();
        store
            .upload_part(
                &upload_id,
                2,
                ChunkRef::without_secret(ChunkId([0x11; 32])),
                1024,
            )
            .unwrap();

        store.abort_multipart(&upload_id).unwrap();

        // No composition was created — chunks have refcount 0.
        assert_eq!(store.count().unwrap(), 0);

        // Verify the upload is in Aborted state — cannot finalize.
        let result = store.finalize_multipart(&upload_id);
        assert!(result.is_err());
    }

    #[test]
    fn aborted_multipart_rejects_further_parts() {
        let store = setup();
        let upload_id = store.start_multipart(test_ns()).unwrap();
        store.abort_multipart(&upload_id).unwrap();

        let result = store.upload_part(
            &upload_id,
            1,
            ChunkRef::without_secret(ChunkId([0x10; 32])),
            512,
        );
        assert!(result.is_err());
    }

    // --- Scenario: Delete a composition (refcount tracking) ---
    #[test]
    fn delete_returns_chunk_ids_for_refcount_decrement() {
        let store = setup();
        let c5 = ChunkId([0x05; 32]);
        let c6 = ChunkId([0x06; 32]);
        let id = store
            .create(
                test_ns(),
                vec![
                    kiseki_common::ids::ChunkRef::without_secret(c5),
                    kiseki_common::ids::ChunkRef::without_secret(c6),
                ],
                1024,
            )
            .unwrap();

        let result = store.delete(id).unwrap();
        // Caller uses the returned chunk IDs to decrement refcounts.
        assert_eq!(result, DeleteResult::Removed(vec![c5, c6]));
        assert!(store.get(id).is_err());
    }

    // --- Scenario: Delete composition with object versioning enabled ---
    #[test]
    fn versioned_delete_creates_delete_marker() {
        let store = CompositionStore::new();
        let mut ns = make_ns(10, test_tenant(), test_shard());
        ns.versioning_enabled = true;
        store.add_namespace(ns);

        let c1 = ChunkId([0x01; 32]);
        let id = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(c1)],
                100,
            )
            .unwrap();
        assert_eq!(store.get(id).unwrap().version, 1);

        // Create versions v2, v3.
        store
            .update(
                id,
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0x02; 32],
                ))],
                200,
            )
            .unwrap();
        store
            .update(
                id,
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0x03; 32],
                ))],
                300,
            )
            .unwrap();
        assert_eq!(store.get(id).unwrap().version, 3);

        let result = store.delete(id).unwrap();
        assert_eq!(result, DeleteResult::DeleteMarker);

        // Composition still exists (versioned — not removed).
        let comp = store.get(id).unwrap();
        // Version bumped for the tombstone.
        assert_eq!(comp.version, 4);
        // Chunk refcounts are NOT decremented (caller checks DeleteMarker).
    }

    // --- Scenario: Intra-tenant dedup — same chunk ID yields same ref ---
    #[test]
    fn intra_tenant_dedup_same_chunk_id() {
        let store = setup();
        let chunk_abc = ChunkId([0xab; 32]); // sha256(P) = "abc"

        let id_a = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(chunk_abc)],
                1024,
            )
            .unwrap();
        let id_b = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(chunk_abc)],
                1024,
            )
            .unwrap();

        let comp_a = store.get(id_a).unwrap();
        let comp_b = store.get(id_b).unwrap();

        // Both compositions reference the same chunk — refcount would be 2.
        assert_eq!(
            comp_a.chunks,
            vec![kiseki_common::ids::ChunkRef::without_secret(chunk_abc)]
        );
        assert_eq!(
            comp_b.chunks,
            vec![kiseki_common::ids::ChunkRef::without_secret(chunk_abc)]
        );
        // The ChunkStore (separate) handles the actual refcount.
    }

    // --- Scenario: Cross-tenant dedup (default tenants) ---
    #[test]
    fn cross_tenant_dedup_same_chunk_id() {
        let store = CompositionStore::new();
        let tenant_pharma = OrgId(uuid::Uuid::from_u128(100));
        let tenant_biotech = OrgId(uuid::Uuid::from_u128(200));
        store.add_namespace(make_ns(10, tenant_pharma, test_shard()));
        store.add_namespace(make_ns(20, tenant_biotech, test_shard()));

        let chunk_abc = ChunkId([0xab; 32]);
        let ns_pharma = NamespaceId(uuid::Uuid::from_u128(10));
        let ns_biotech = NamespaceId(uuid::Uuid::from_u128(20));

        let id_p = store
            .create(
                ns_pharma,
                vec![kiseki_common::ids::ChunkRef::without_secret(chunk_abc)],
                1024,
            )
            .unwrap();
        let id_b = store
            .create(
                ns_biotech,
                vec![kiseki_common::ids::ChunkRef::without_secret(chunk_abc)],
                1024,
            )
            .unwrap();

        // Both compositions reference the same chunk ID — dedup at ChunkStore.
        assert_eq!(
            store.get(id_p).unwrap().chunks,
            vec![kiseki_common::ids::ChunkRef::without_secret(chunk_abc)]
        );
        assert_eq!(
            store.get(id_b).unwrap().chunks,
            vec![kiseki_common::ids::ChunkRef::without_secret(chunk_abc)]
        );
        // Different tenants own the compositions.
        assert_eq!(store.get(id_p).unwrap().tenant_id, tenant_pharma);
        assert_eq!(store.get(id_b).unwrap().tenant_id, tenant_biotech);
    }

    // --- Scenario: No cross-tenant dedup for HMAC opted-out tenant ---
    #[test]
    fn hmac_tenant_different_chunk_id_no_dedup() {
        let store = CompositionStore::new();
        let tenant_defense = OrgId(uuid::Uuid::from_u128(300));
        let tenant_pharma = OrgId(uuid::Uuid::from_u128(100));
        store.add_namespace(make_ns(30, tenant_defense, test_shard()));
        store.add_namespace(make_ns(10, tenant_pharma, test_shard()));

        // HMAC-derived chunk ID vs SHA256 chunk ID for the same plaintext.
        let chunk_hmac = ChunkId([0xde; 32]); // HMAC(P, defense_key) = "def456"
        let chunk_sha = ChunkId([0xab; 32]); // sha256(P) = "abc123"

        let ns_defense = NamespaceId(uuid::Uuid::from_u128(30));
        let ns_pharma = NamespaceId(uuid::Uuid::from_u128(10));

        let id_d = store
            .create(
                ns_defense,
                vec![kiseki_common::ids::ChunkRef::without_secret(chunk_hmac)],
                1024,
            )
            .unwrap();
        let id_p = store
            .create(
                ns_pharma,
                vec![kiseki_common::ids::ChunkRef::without_secret(chunk_sha)],
                1024,
            )
            .unwrap();

        // Different chunk IDs — no dedup match.
        assert_ne!(
            store.get(id_d).unwrap().chunks[0],
            store.get(id_p).unwrap().chunks[0]
        );
    }

    // --- Scenario: Namespace inherits compliance tags ---
    #[test]
    fn namespace_inherits_org_compliance_tags() {
        use crate::namespace::ComplianceTag;

        let org_tags = vec![ComplianceTag::Hipaa, ComplianceTag::Gdpr];
        let ns = Namespace {
            id: test_ns(),
            tenant_id: test_tenant(),
            shard_id: test_shard(),
            read_only: false,
            versioning_enabled: false,
            compliance_tags: vec![ComplianceTag::RevFadp],
            tier_policy: Vec::new(),
            size_band_pools: crate::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        };

        let effective = ns.effective_compliance_tags(&org_tags);
        assert_eq!(
            effective,
            vec![
                ComplianceTag::Hipaa,
                ComplianceTag::Gdpr,
                ComplianceTag::RevFadp
            ]
        );
    }

    #[test]
    fn namespace_compliance_tags_dedup() {
        use crate::namespace::ComplianceTag;

        let org_tags = vec![ComplianceTag::Hipaa];
        let ns = Namespace {
            id: test_ns(),
            tenant_id: test_tenant(),
            shard_id: test_shard(),
            read_only: false,
            versioning_enabled: false,
            compliance_tags: vec![ComplianceTag::Hipaa, ComplianceTag::Gdpr],
            tier_policy: Vec::new(),
            size_band_pools: crate::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        };

        let effective = ns.effective_compliance_tags(&org_tags);
        // HIPAA appears once despite being in both org and namespace.
        assert_eq!(effective, vec![ComplianceTag::Hipaa, ComplianceTag::Gdpr]);
    }

    // --- Scenario: Chunk write fails during composition create ---
    #[test]
    fn chunk_write_failure_aborts_create_no_partial_state() {
        // Composition creates take chunk IDs after the caller confirms
        // chunk writes. If the caller does not pass chunk IDs (simulating
        // a chunk write failure), no composition is created.
        let store = setup();
        let initial_count = store.count().unwrap();

        // Simulate: chunk write failed, so we never call create().
        // Verify the store has no partial state.
        assert_eq!(store.count().unwrap(), initial_count);

        // Also: creating with valid chunks then deleting leaves no trace.
        let id = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0xff; 32],
                ))],
                100,
            )
            .unwrap();
        assert_eq!(store.count().unwrap(), initial_count + 1);
        let _ = store.delete(id).unwrap();
        assert_eq!(store.count().unwrap(), initial_count);
    }

    // --- Scenario: Delta commit fails after chunk write succeeds ---
    #[test]
    fn delta_commit_failure_rollback_removes_composition() {
        let store = setup();
        let c20 = ChunkId([0x20; 32]);
        let id = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(c20)],
                4096,
            )
            .unwrap();

        // Simulate delta commit failure: caller rolls back by deleting.
        let result = store.delete(id).unwrap();
        assert_eq!(result, DeleteResult::Removed(vec![c20]));
        assert!(store.get(id).is_err());
        // c20 now has refcount 0 (returned to caller for GC).
    }

    // --- Scenario: Collective checkpoint announcement (I-WA1) ---
    #[test]
    fn advisory_hint_does_not_affect_create_correctness() {
        // Advisory hints are pass-through — composition operations succeed
        // identically with or without them (I-WA1).
        let store = setup();
        let chunks = vec![ChunkRef::without_secret(ChunkId([0xcc; 32]))];

        // Create without any advisory context.
        let id = store.create(test_ns(), chunks.clone(), 4096).unwrap();
        let comp = store.get(id).unwrap().clone();

        // Verify the composition is correct regardless of advisory state.
        assert_eq!(comp.chunks, chunks);
        assert_eq!(comp.size, 4096);
        assert_eq!(comp.version, 1);
    }

    // --- Scenario: Retention-intent { final } ---
    #[test]
    fn retention_intent_does_not_change_multipart_finalize() {
        // retention_intent is advisory — finalize semantics are unchanged.
        let store = setup();
        let upload_id = store.start_multipart(test_ns()).unwrap();

        store
            .upload_part(
                &upload_id,
                1,
                ChunkRef::without_secret(ChunkId([0xa0; 32])),
                512,
            )
            .unwrap();
        store
            .upload_part(
                &upload_id,
                2,
                ChunkRef::without_secret(ChunkId([0xa1; 32])),
                512,
            )
            .unwrap();

        let comp_id = store.finalize_multipart(&upload_id).unwrap();
        let comp = store.get(comp_id).unwrap();

        // I-L5: chunks confirmed and visible only after finalize.
        assert_eq!(comp.chunks.len(), 2);
        assert_eq!(comp.size, 1024);
        // I-C2: refcount semantics unchanged by advisory hints.
    }

    // --- Scenario: Caller-scoped refcount activity telemetry ---
    #[test]
    fn rapid_creates_tracked_by_store_count() {
        // Telemetry is an observability concern; unit-level validation:
        // the store tracks composition count accurately under rapid mutations.
        let store = setup();
        let mut ids = Vec::new();
        for i in 0u8..10 {
            let id = store
                .create(
                    test_ns(),
                    vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                        [i; 32],
                    ))],
                    100,
                )
                .unwrap();
            ids.push(id);
        }
        assert_eq!(store.count().unwrap(), 10);

        for id in &ids[..5] {
            let _ = store.delete(*id).unwrap();
        }
        assert_eq!(store.count().unwrap(), 5);
    }

    // --- Scenario: Hint cannot enable cross-namespace creation (I-WA14) ---
    #[test]
    fn create_in_unauthorized_namespace_rejected_regardless_of_hints() {
        let store = setup();
        // Namespace 99 does not exist — any create attempt is rejected
        // regardless of advisory context.
        let bogus_ns = NamespaceId(uuid::Uuid::from_u128(99));
        let result = store.create(bogus_ns, vec![], 0);
        assert!(matches!(
            result,
            Err(CompositionError::NamespaceNotFound(_))
        ));
    }

    // --- Scenario: Advisory disabled — composition path unaffected (I-WA2) ---
    #[test]
    fn all_ops_succeed_without_advisory_context() {
        // Full lifecycle without any advisory integration — correctness
        // is identical (I-WA2).
        let store = setup();

        // Create.
        let c1 = ChunkId([0x01; 32]);
        let id = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(c1)],
                1024,
            )
            .unwrap();

        // Update.
        let c2 = ChunkId([0x02; 32]);
        let v2 = store
            .update(
                id,
                vec![
                    kiseki_common::ids::ChunkRef::without_secret(c1),
                    kiseki_common::ids::ChunkRef::without_secret(c2),
                ],
                2048,
            )
            .unwrap();
        assert_eq!(v2, 2);

        // Multipart.
        let upload_id = store.start_multipart(test_ns()).unwrap();
        store
            .upload_part(
                &upload_id,
                1,
                ChunkRef::without_secret(ChunkId([0x10; 32])),
                512,
            )
            .unwrap();
        let mp_id = store.finalize_multipart(&upload_id).unwrap();
        assert!(store.get(mp_id).is_ok());

        // Delete.
        let result = store.delete(id).unwrap();
        assert!(matches!(result, DeleteResult::Removed(_)));
    }

    // ---------------------------------------------------------------
    // B1 — concurrent-write contention witness.
    //
    // The pre-B1 contention curve on `InProcessPersistent` regressed
    // at concurrency >= 8: 1→4 scaled linearly, 4→8 plateaued, 8→16
    // *fell back* to 1-thread speed (lock convoy on the outer
    // `Arc<Mutex<CompositionStore>>`). After B1, the per-store locks
    // are field-grained (storage + namespaces + multiparts each have
    // their own Mutex / RwLock), so concurrent PUTs on disjoint
    // composition_ids no longer serialize on a single mutex.
    //
    // This test pins the property: 16 worker threads each do K
    // create()s against a shared `Arc<CompositionStore>`. We assert
    // the final count is exactly `16 * K` and the run completes
    // within a generous wall budget (10 s on any sane dev box).
    // The wall budget is a regression-only guard, NOT a perf gate —
    // the actual perf measurement lives in `kiseki-profile`.
    //
    // Runs in well under 1 s on the in-memory `MemoryStorage`
    // backend; no `#[ignore = "slow:…"]` annotation needed.
    // ---------------------------------------------------------------
    #[test]
    fn concurrent_creates_scale_to_sixteen_writers() {
        use std::sync::Arc;
        use std::time::Instant;

        const WORKERS: usize = 16;
        const PER_WORKER: usize = 200;

        let store = Arc::new(setup());
        let started = Instant::now();
        let handles: Vec<_> = (0..WORKERS)
            .map(|w| {
                let store = Arc::clone(&store);
                std::thread::spawn(move || {
                    for i in 0..PER_WORKER {
                        // Distinct chunk_ids per write so there's no
                        // accidental dedup short-circuit at the
                        // composition-table layer.
                        let mut chunk_bytes = [0u8; 32];
                        chunk_bytes[0] = u8::try_from(w).expect("WORKERS fits in u8");
                        let i_bytes = u16::try_from(i)
                            .expect("PER_WORKER fits in u16")
                            .to_le_bytes();
                        chunk_bytes[1] = i_bytes[0];
                        chunk_bytes[2] = i_bytes[1];
                        store
                            .create(
                                test_ns(),
                                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                                    chunk_bytes,
                                ))],
                                1024,
                            )
                            .expect("concurrent create");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("worker thread");
        }
        let elapsed = started.elapsed();

        // Correctness: every create produced a fresh row.
        assert_eq!(
            store.count().unwrap(),
            (WORKERS * PER_WORKER) as u64,
            "all concurrent creates should land",
        );
        // Regression guard: 3200 creates against an in-memory
        // backend should finish well under 10 s. If a future change
        // re-introduces a global lock, this trips.
        assert!(
            elapsed.as_secs() < 10,
            "concurrent_creates ran for {elapsed:?} — possible lock-convoy regression",
        );
    }

    // ---------------------------------------------------------------
    // Read-cache (LRU) tests — ADR-042 post-V3 perf sweep.
    //
    // Goal: prove the cache is correct, not that it's fast. The
    // interesting cases are: hit returns a value, mutation
    // invalidates so subsequent reads see the new value, and
    // hydrator-side `invalidate_cache` lets follower reads observe
    // post-batch state.
    // ---------------------------------------------------------------

    #[test]
    fn read_cache_hit_returns_value() {
        let store = setup();
        let id = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0x01; 32],
                ))],
                1024,
            )
            .unwrap();

        // First get populates the cache; second hits the cache.
        let first = store.get(id).unwrap();
        let second = store.get(id).unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(first.version, second.version);
        assert_eq!(first.chunks, second.chunks);
    }

    #[test]
    fn read_cache_invalidates_on_update() {
        let store = setup();
        let id = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0x01; 32],
                ))],
                100,
            )
            .unwrap();
        // Prime the cache with v=1.
        let v1 = store.get(id).unwrap();
        assert_eq!(v1.version, 1);

        // Update bumps to v=2 and must drop the cache entry.
        let v2 = store
            .update(
                id,
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0x02; 32],
                ))],
                200,
            )
            .unwrap();
        assert_eq!(v2, 2);

        // Subsequent get must reflect the post-update version, not
        // the pre-update cached value.
        let after = store.get(id).unwrap();
        assert_eq!(after.version, 2);
        assert_eq!(after.size, 200);
        assert_eq!(
            after.chunks,
            vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                [0x02; 32]
            ))]
        );
    }

    #[test]
    fn read_cache_invalidates_on_delete() {
        let store = setup();
        let id = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0x01; 32],
                ))],
                100,
            )
            .unwrap();
        // Prime cache.
        let _ = store.get(id).unwrap();

        store.delete(id).unwrap();
        // Post-delete get must miss cache and surface NotFound from
        // the storage backend, not return the cached pre-delete value.
        assert!(matches!(
            store.get(id),
            Err(CompositionError::CompositionNotFound(_))
        ));
    }

    #[test]
    fn read_cache_invalidates_on_rename() {
        let store = setup();
        store.add_namespace(make_ns(11, test_tenant(), test_shard()));
        let id = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0x01; 32],
                ))],
                100,
            )
            .unwrap();
        let _ = store.get(id).unwrap();

        store
            .rename(id, NamespaceId(uuid::Uuid::from_u128(11)))
            .unwrap();

        let after = store.get(id).unwrap();
        assert_eq!(after.namespace_id, NamespaceId(uuid::Uuid::from_u128(11)));
    }

    #[test]
    fn read_cache_invalidates_on_set_content_type() {
        let store = setup();
        let id = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0x01; 32],
                ))],
                100,
            )
            .unwrap();
        let v1 = store.get(id).unwrap();
        assert_eq!(v1.content_type, None);

        store
            .set_content_type(id, "application/json", &key())
            .unwrap();

        let after = store.get(id).unwrap();
        assert_eq!(opened(&after).as_deref(), Some("application/json"));
    }

    #[test]
    fn invalidate_cache_drops_single_entry() {
        let store = setup();
        let id = store
            .create(
                test_ns(),
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0x01; 32],
                ))],
                100,
            )
            .unwrap();

        // Prime, then bypass CompositionOps to mutate storage
        // directly — simulates what the hydrator does on a follower
        // via `with_storage_locked`. Without the explicit
        // invalidate_cache call below, the next get would return a
        // stale clone.
        let _ = store.get(id).unwrap();
        store.with_storage_locked(|s| {
            let mut comp = s.get(id).unwrap().unwrap();
            comp.version = 99;
            comp.size = 999;
            s.put(comp).unwrap();
        });

        // Without invalidate_cache → stale.
        let stale = store.get(id).unwrap();
        assert_eq!(stale.version, 1);

        // After invalidate_cache → fresh from storage.
        store.invalidate_cache(id);
        let fresh = store.get(id).unwrap();
        assert_eq!(fresh.version, 99);
        assert_eq!(fresh.size, 999);
    }

    #[test]
    fn clear_cache_drops_every_entry() {
        let store = setup();
        let id_a = store.create(test_ns(), vec![], 1).unwrap();
        let id_b = store.create(test_ns(), vec![], 2).unwrap();
        // Prime both.
        let _ = store.get(id_a).unwrap();
        let _ = store.get(id_b).unwrap();

        store.clear_cache();
        // Both must miss cache and re-fetch — no panic, correct
        // values.
        assert_eq!(store.get(id_a).unwrap().size, 1);
        assert_eq!(store.get(id_b).unwrap().size, 2);
    }

    /// ADR-045 §D3: the tier policy round-trips through the
    /// `NamespaceCreate` delta payload, and a legacy 49-byte payload
    /// (no appended section) decodes to an empty policy.
    #[test]
    fn namespace_tier_policy_round_trips() {
        use crate::namespace::{Namespace, TierQuota};
        use kiseki_common::ids::{NamespaceId, OrgId, ShardId};
        let ns = Namespace {
            id: NamespaceId(uuid::Uuid::from_u128(7)),
            tenant_id: OrgId(uuid::Uuid::from_u128(8)),
            shard_id: ShardId(uuid::Uuid::from_u128(9)),
            read_only: false,
            versioning_enabled: true,
            compliance_tags: Vec::new(),
            tier_policy: vec![
                TierQuota {
                    tier: "fast".into(),
                    quota_bytes: 10 * 1024 * 1024 * 1024 * 1024,
                },
                TierQuota {
                    tier: "cold".into(),
                    quota_bytes: 0,
                },
            ],
            size_band_pools: crate::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        };
        let bytes = encode_namespace_create_payload(&ns);
        let back = decode_namespace_create_payload(&bytes).expect("decode");
        assert_eq!(back.tier_policy, ns.tier_policy);
        assert!(back.versioning_enabled);

        // Legacy fixed-length payload (no tier section) → empty policy.
        let legacy = &bytes[..NAMESPACE_CREATE_PAYLOAD_LEN];
        let back_legacy = decode_namespace_create_payload(legacy).expect("legacy decode");
        assert_eq!(
            back_legacy.tier_policy,
            [] as [crate::namespace::TierQuota; 0]
        );
    }

    /// ADR-048 — the `MigrateChunkLocations` payload round-trips
    /// chunk-index → `(offset_in_slab, length)` entries through the
    /// log delta encoding so followers see exactly the same
    /// composition-state mutation the leader committed.
    #[test]
    fn migrate_chunk_locations_payload_round_trip() {
        let comp = CompositionId(uuid::Uuid::from_u128(99));
        let slab = kiseki_common::SlabId(uuid::Uuid::from_u128(77));
        let entries = vec![(0u32, 0u64, 16u32), (1, 16, 32), (5, 1024, 65_536)];
        let payload = encode_migrate_chunk_locations_payload(comp, "cold-ec", slab, &entries);
        let decoded = decode_migrate_chunk_locations_payload(&payload).expect("decode");
        assert_eq!(decoded.composition_id, comp);
        assert_eq!(decoded.pool_name, "cold-ec");
        assert_eq!(decoded.slab_id, slab);
        assert_eq!(decoded.entries, entries);
        // Truncated payload → None, never panics.
        assert!(decode_migrate_chunk_locations_payload(&payload[..10]).is_none());
        // Empty entries section is valid.
        let empty = encode_migrate_chunk_locations_payload(comp, "p", slab, &[]);
        let decoded = decode_migrate_chunk_locations_payload(&empty).expect("decode-empty");
        assert_eq!(decoded.entries, [] as [(u32, u64, u32); 0]);
    }

    /// ADR-024 2026-05-31 amendment: the per-namespace size-band pool
    /// selector round-trips through the `NamespaceCreate` payload, and
    /// pre-amendment payloads (no bands section after `tier_policy`)
    /// decode to the default empty selector.
    #[test]
    fn namespace_size_band_pools_round_trip() {
        use crate::namespace::{Namespace, NamespaceSizeBandPools, TierQuota};
        use kiseki_common::ids::{NamespaceId, OrgId, ShardId};

        let ns = Namespace {
            id: NamespaceId(uuid::Uuid::from_u128(11)),
            tenant_id: OrgId(uuid::Uuid::from_u128(12)),
            shard_id: ShardId(uuid::Uuid::from_u128(13)),
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: vec![TierQuota {
                tier: "fast".into(),
                quota_bytes: 1024,
            }],
            size_band_pools: NamespaceSizeBandPools {
                inline: Some("nvme-meta".into()),
                replicated: None,
                ec: Some("bulk-ec".into()),
            },
            read_staleness_pref_ms: None,
        };
        let bytes = encode_namespace_create_payload(&ns);
        let back = decode_namespace_create_payload(&bytes).expect("decode");
        assert_eq!(back.size_band_pools, ns.size_band_pools);
        assert_eq!(back.tier_policy, ns.tier_policy);

        // Pre-amendment payload: tier policy present but no bands section.
        // We truncate at the byte right after the tier-policy section by
        // re-encoding with empty bands and chopping the trailing 1-byte
        // flag (which is zero in that case).
        let mut empty = ns.clone();
        empty.size_band_pools = NamespaceSizeBandPools::default();
        let mut empty_bytes = encode_namespace_create_payload(&empty);
        // The last byte is the bands_flag = 0; drop it to simulate a
        // record written before the amendment.
        assert_eq!(empty_bytes.last(), Some(&0u8));
        empty_bytes.pop();
        let back_legacy =
            decode_namespace_create_payload(&empty_bytes).expect("pre-amendment decode");
        assert!(back_legacy.size_band_pools.is_empty());
        assert_eq!(back_legacy.tier_policy, empty.tier_policy);
    }

    // -- Composition-create payload round-trip (the one wire shape) --------

    #[test]
    fn create_payload_round_trip_nameless() {
        // Nameless Create (NFS / internal): no name, no lens, no seq.
        let comp_id = CompositionId(uuid::Uuid::from_u128(1));
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let before = crate::node::now_ms();
        let bytes = encode_composition_create_payload(comp_id, ns_id, 7, None, &[], None);
        let (c, n, s, name, lens, seq, node, written_ms) =
            decode_composition_create_payload(&bytes).expect("nameless decode");
        assert_eq!(c, comp_id);
        assert_eq!(n, ns_id);
        assert_eq!(s, 7);
        assert!(name.is_none());
        assert!(lens.is_none());
        assert!(seq.is_none());
        assert!((before..=crate::node::now_ms()).contains(&written_ms));
        assert!(node.is_none());
    }

    #[test]
    fn create_payload_round_trip_named_sync() {
        // Sync-surface named Create: name present, no lens, no seq.
        let comp_id = CompositionId(uuid::Uuid::from_u128(1));
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let bytes =
            encode_composition_create_payload(comp_id, ns_id, 32, Some("named/sync"), &[], None);
        let (_c, _n, _s, name, lens, seq, node, _) =
            decode_composition_create_payload(&bytes).expect("named-sync decode");
        assert_eq!(name.as_deref(), Some("named/sync"));
        assert!(lens.is_none());
        assert!(seq.is_none());
        assert!(node.is_none());
    }

    #[test]
    fn create_payload_round_trip_named_async_with_seq() {
        use kiseki_common::ids::NodeId;
        use kiseki_common::time::HybridLogicalClock;
        use kiseki_log::intent::PerspectiveSeq;
        let comp_id = CompositionId(uuid::Uuid::from_u128(7));
        let ns_id = NamespaceId(uuid::Uuid::from_u128(13));
        let seq = PerspectiveSeq(HybridLogicalClock {
            physical_ms: 0xDEAD_BEEF,
            logical: 0xCAFE,
            node_id: NodeId(42),
        });
        let bytes = encode_composition_create_payload(
            comp_id,
            ns_id,
            128,
            Some("lww/file.bin"),
            &[],
            Some(seq),
        );
        let (c, n, s, name, lens, decoded_seq, node, written_ms) =
            decode_composition_create_payload(&bytes).expect("named-async decode");
        assert_eq!(c, comp_id);
        assert_eq!(n, ns_id);
        assert_eq!(s, 128);
        assert_eq!(name.as_deref(), Some("lww/file.bin"));
        assert_eq!(written_ms, 0xDEAD_BEEF);
        assert!(lens.is_none());
        assert_eq!(decoded_seq, Some(seq));
        assert!(node.is_none());
    }

    #[test]
    fn create_payload_round_trip_named_with_seq_and_lens() {
        use kiseki_common::ids::NodeId;
        use kiseki_common::time::HybridLogicalClock;
        use kiseki_log::intent::PerspectiveSeq;
        let comp_id = CompositionId(uuid::Uuid::from_u128(9));
        let ns_id = NamespaceId(uuid::Uuid::from_u128(13));
        let seq = PerspectiveSeq(HybridLogicalClock {
            physical_ms: 1_000_000,
            logical: 3,
            node_id: NodeId(1),
        });
        let lens = vec![100u32, 200, 300];
        let bytes = encode_composition_create_payload(
            comp_id,
            ns_id,
            600,
            Some("multipart/key"),
            &lens,
            Some(seq),
        );
        let (_c, _n, _s, name, decoded_lens, decoded_seq, node, _) =
            decode_composition_create_payload(&bytes).expect("named+lens+seq decode");
        assert_eq!(name.as_deref(), Some("multipart/key"));
        assert_eq!(decoded_lens, Some(lens));
        assert_eq!(decoded_seq, Some(seq));
        assert!(node.is_none());
    }

    #[test]
    fn a_node_payload_round_trips_and_is_strict() {
        use crate::node::{NameCondition, NodeKind, PosixAttrs};
        let comp_id = CompositionId(uuid::Uuid::from_u128(1));
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let node = NodeCreate {
            kind: NodeKind::Symlink("../there".into()),
            condition: NameCondition::Absent,
            verifier: Some([7; 8]),
            posix: Some(PosixAttrs {
                mode: 0o640,
                uid: 1,
                gid: 2,
                mtime_ms: 3,
            }),
            content_type: Some("text/plain".into()),
            ..NodeCreate::default()
        };
        let bytes =
            encode_node_create_payload(comp_id, ns_id, "a/link", &node, &RightsNote::default())
                .unwrap();
        let decoded = decode_composition_create_payload(&bytes).unwrap();
        let written_ms = decoded.7;
        assert_eq!(
            decoded,
            (
                comp_id,
                ns_id,
                0,
                Some("a/link".into()),
                None,
                None,
                Some(node),
                written_ms
            )
        );
        for len in COMPOSITION_CREATE_PAYLOAD_PREFIX_LEN..bytes.len() {
            // Without the node it is an S3 object's.
            let cut = decode_composition_create_payload(&bytes[..len]);
            assert!(cut.is_none_or(|c| c.6.is_none()), "{len}");
        }
        let long = [bytes, vec![0]].concat();
        assert!(decode_composition_create_payload(&long).is_none());
    }

    #[test]
    fn create_payload_rejects_trailing_bytes() {
        // Trailing bytes after a well-formed payload are a structural
        // error — the decoder returns None and the hydrator records a
        // permanent skip.
        let comp_id = CompositionId(uuid::Uuid::from_u128(1));
        let ns_id = NamespaceId(uuid::Uuid::from_u128(2));
        let mut bytes = encode_composition_create_payload(comp_id, ns_id, 7, None, &[], None);
        bytes.push(0xAB);
        assert!(decode_composition_create_payload(&bytes).is_none());
    }

    #[test]
    fn create_payload_rejects_short_prefix() {
        // Shorter than the fixed 40-byte prefix — structural failure.
        assert!(decode_composition_create_payload(&[0u8; 5]).is_none());
    }

    /// P4 (#226) — volatile create overlay: rows + name bindings
    /// created at ack time on async surfaces, durably materialized by
    /// the hydrator (drain tests live in `hydrator::tests`).
    mod volatile_overlay {
        use super::*;

        /// `If-None-Match: *` — rejects when any existing binding is
        /// visible.
        struct IfNoneMatchStar;
        impl ConditionalCheck for IfNoneMatchStar {
            fn check(&self, existing: Option<CompositionId>) -> Result<(), String> {
                if existing.is_some() {
                    Err("precondition failed: object exists".to_owned())
                } else {
                    Ok(())
                }
            }
        }

        /// I-V2: no read answers from a pending row; a read can only learn
        /// that it is there, and wait.
        #[test]
        fn a_pending_row_is_announced_but_not_read() {
            let store = setup();
            let stored = store
                .create_with_name(test_ns(), "k1", None, vec![], 1, &key())
                .unwrap();
            let held = store
                .create_with_name_volatile(test_ns(), "k1", None, vec![], 2, &key())
                .unwrap();
            let reads = || {
                (
                    store.get(held).is_ok(),
                    store.lookup_by_name(test_ns(), "k1", &key()).unwrap(),
                    store.name_for(held, &key()).unwrap().is_some(),
                    store.list_names(test_ns(), None, &key()).unwrap()[0].1,
                    store.list_by_namespace(test_ns()).unwrap().len(),
                )
            };
            assert_eq!(reads(), (false, Some(stored), false, stored, 1));
            let awaited = || {
                (
                    store.any_awaited(&[stored, held]),
                    store.pending_named(test_ns(), "k1", &key()),
                    store.pending_in(test_ns()),
                )
            };
            // It may still be refused: nobody waits for it.
            assert_eq!(awaited(), (false, vec![], vec![]));
            store.accept_pending(held);
            assert_eq!(awaited(), (true, vec![held], vec![held]));
            assert_eq!(store.get_written(held).unwrap().size, 2);
            // An acknowledged write is waited for only so long, and then its
            // slot can go to another.
            let long_ago = std::time::Instant::now().checked_sub(HELD_WAIT_MAX);
            store.pending.write().get_mut(&held).unwrap().accepted = long_ago;
            assert_eq!(awaited(), (false, vec![], vec![]));
            assert_eq!(store.pending_len(), 1);
        }

        /// A write that overwrote a pending one and is then refused leaves
        /// the name to the one before it; one that is stored does not.
        #[test]
        fn a_refused_write_gives_the_name_back() {
            let store = setup();
            let put = || {
                let id = store
                    .create_with_name_volatile(test_ns(), "k", None, vec![], 1, &key())
                    .unwrap();
                store.accept_pending(id);
                id
            };
            let named = || store.pending_named(test_ns(), "k", &key());
            let (first, refused) = (put(), put());
            store.discard_volatile(refused);
            assert_eq!(named(), vec![first]);
            let stored = put();
            store.drain_pending(stored);
            assert_eq!(named(), vec![]);
            assert_eq!(store.pending_len(), 1, "the first is still to be stored");
        }

        /// Between the hydrator's commit and its drain a row is held and
        /// stored. Two deletes then release its chunks once, not twice.
        #[test]
        fn a_row_held_and_stored_is_deleted_once() {
            let store = setup();
            let id = store.create_volatile(test_ns(), vec![], 1).unwrap();
            let row = store.get_written(id).unwrap();
            store.with_storage_locked(|s| s.put(row)).unwrap();
            assert!(matches!(store.delete(id), Ok(DeleteResult::Removed(_))));
            assert!(store.delete(id).is_err(), "deleted twice");
        }

        /// HARD CONSTRAINT pin: the overlay must NOT be visible
        /// through the `CompositionStorage` trait. The hydrator's
        /// `Staging::view` reads raw storage via `with_storage_locked`
        /// DELIBERATELY — that bypass is what makes the ingress
        /// node's own hydrator stage the durable put. If the overlay
        /// leaked into `CompositionStorage::get`, the skip-on-exists
        /// check in `stage_create` would orphan the row (never
        /// durable, unrecoverable on replay).
        #[test]
        fn volatile_overlay_invisible_to_storage_trait() {
            let store = setup();
            let id = store
                .create_with_name_volatile(test_ns(), "k1", None, vec![], 64, &key())
                .unwrap();

            // Its writer sees it...
            assert!(store.get_written(id).is_ok());
            // ...but ABSENT through the raw storage trait (the
            // hydrator's view).
            assert!(
                store.with_storage_locked(|s| s.get(id).unwrap()).is_none(),
                "volatile row leaked into CompositionStorage::get — \
                 the hydrator would skip-on-exists and the row would \
                 never be durably materialized",
            );
            assert!(
                store
                    .with_storage_locked(|s| s
                        .name_lookup(test_ns(), &token(test_ns(), "k1"))
                        .unwrap())
                    .is_none(),
                "volatile name binding leaked into the storage name index",
            );
        }

        #[test]
        fn discard_volatile_drops_row_and_names() {
            let store = setup();
            let id = store
                .create_with_name_volatile(test_ns(), "k1", None, vec![], 0, &key())
                .unwrap();

            assert!(store.discard_volatile(id));
            assert!(store.get(id).is_err());
            assert_eq!(store.lookup_by_name(test_ns(), "k1", &key()).unwrap(), None);
            assert_eq!(store.pending_len(), 0);
            // Second discard: row already gone.
            assert!(!store.discard_volatile(id));
        }

        fn waits(store: &CompositionStore) -> (u64, u64) {
            let mut waits = (0, 0);
            let room = store.rooms.for_a_write(test_tenant(), test_ns());
            let _ = room.have(1, |_, of| {
                waits = (of(test_ns()).writes, of(test_ns()).parts);
                false
            });
            waits
        }

        /// `I-T2`: a held row has its room until it is stored, refused, or nobody waits for
        /// it any more.
        #[test]
        fn a_held_row_gives_its_room_back_when_it_is_over() {
            let store = setup();
            let held = |name: &str| {
                let id = store
                    .create_with_name_volatile(test_ns(), name, None, vec![], 7, &key())
                    .unwrap();
                let room = store.rooms.for_a_write(test_tenant(), test_ns());
                room.set(7);
                store.keep_room(id, Arc::clone(&room));
                (id, room)
            };
            let (refused, _) = held("a");
            assert_eq!(waits(&store).0, 7);
            store.discard_volatile(refused);
            assert_eq!(waits(&store).0, 0);

            // Who made the write may have the room still; the row counts from then on.
            let (stored, _room) = held("b");
            store.drain_pending(stored);
            assert_eq!(waits(&store).0, 0);

            let (lost, _) = held("c");
            store.accept_pending(lost);
            store.give_up_expired_rooms();
            assert_eq!(waits(&store).0, 7);
            let long_ago = std::time::Instant::now().checked_sub(HELD_WAIT_MAX);
            store.pending.write().get_mut(&lost).unwrap().accepted = long_ago;
            store.give_up_expired_rooms();
            assert_eq!(waits(&store).0, 0);
        }

        /// The parts of an upload count until the upload ends or its object is stored, also
        /// when the client was not told that it is.
        #[test]
        fn parts_count_until_their_object_does() {
            let store = setup();
            let chunk = |n: u8| ChunkRef::without_secret(ChunkId([n; 32]));
            let start = || {
                let upload = store.start_multipart(test_ns()).unwrap();
                store.upload_part(&upload, 1, chunk(1), 10).unwrap();
                store.upload_part(&upload, 2, chunk(2), 5).unwrap();
                upload
            };
            let upload = start();
            store.upload_part(&upload, 2, chunk(3), 6).unwrap();
            assert_eq!(waits(&store), (0, 16), "the last part 2");
            store.abort_multipart(&upload).unwrap();
            assert_eq!(waits(&store), (0, 0));

            // The upload ends before the row is stored.
            let upload = start();
            let id = store.finalize_upload(&upload, None, true, None).unwrap();
            store.accept_pending(id);
            store.retire_multipart(&upload, MultipartState::Finalized);
            assert_eq!(waits(&store), (0, 15));
            store.drain_pending(id);
            assert_eq!(waits(&store), (0, 0));

            // Nobody knows how it ended, and it is stored after that.
            let upload = start();
            let id = store.finalize_upload(&upload, None, true, None).unwrap();
            let sent = Completion {
                logged: false,
                room: Arc::clone(&store.multiparts.lock()[&upload].0.room),
            };
            store.sent_completions.lock().insert(id, sent);
            store.undo_finalize(&upload, id);
            assert_eq!(waits(&store), (0, 15));
            store.drain_pending(id);
            assert_eq!(waits(&store), (0, 0));
        }

        /// LWW: draining an older `comp_id` must NOT drop a newer
        /// pending bind on the same name.
        #[test]
        fn drain_pending_keeps_newer_bind_on_same_name() {
            let store = setup();
            let older = store
                .create_with_name_volatile(test_ns(), "k", None, vec![], 1, &key())
                .unwrap();
            let newer = store
                .create_with_name_volatile(test_ns(), "k", None, vec![], 2, &key())
                .unwrap();
            store.accept_pending(older);
            store.accept_pending(newer);
            assert_eq!(
                store.pending_named(test_ns(), "k", &key()),
                vec![older, newer]
            );

            store.drain_pending(older);

            assert_eq!(
                store.pending_named(test_ns(), "k", &key()),
                vec![newer],
                "draining the older comp_id dropped the newer pending \
                 bind on the same name (drain must key off comp_id, \
                 not name)",
            );
            assert!(store.get_written(newer).is_ok());
            assert_eq!(store.pending_len(), 1);
        }

        /// I-V2: a mark holds reads until the Delete is applied, and no longer.
        #[test]
        fn a_deleted_object_is_awaited_until_its_delete_is_applied() {
            let (chunk, shard) = (ChunkId([7; 32]), test_shard());
            let store = setup();
            let refs = vec![ChunkRef::without_secret(chunk)];
            let applied = |seq| {
                let batch = crate::persistent::HydrationBatch::advance(shard, SequenceNumber(seq));
                store.with_storage_locked(|s| s.apply_hydration_batch(batch).unwrap());
            };
            let id = store.create(test_ns(), refs.clone(), 1).unwrap();
            store.mark_deleted(id, shard, SequenceNumber(5)).unwrap();
            assert_eq!(store.released_with(&store.get(id).unwrap()), [chunk]);
            assert!(store.get(id).is_ok(), "the row is the hydrator's");
            assert!(store.awaits_delete(id) && store.any_awaited(&[id]));
            assert_eq!(store.pending_in(test_ns()), vec![id]);
            // The first Delete is the one that removes it.
            store.mark_deleted(id, shard, SequenceNumber(8)).unwrap();
            // An older entry about the object is applied first.
            applied(4);
            store.drain_pending(id);
            assert!(store.awaits_delete(id));

            // Its Delete, and in the same batch a Create under the same id: a
            // completion that was tried again.
            applied(7);
            assert!(!store.any_awaited(&[id]), "the row is of the Create");
            store.drain_pending(id);
            assert!(store.deleted.read().is_empty());
            // Or the hydrator was there before the delete came to its mark.
            store.mark_deleted(id, shard, SequenceNumber(6)).unwrap();
            assert!(!store.awaits_delete(id));

            // A shard base brings the state after the Delete, not the Delete.
            store.mark_deleted(id, shard, SequenceNumber(9)).unwrap();
            store.delete_at(id).unwrap();
            store.base_installed(shard);
            assert!(!store.awaits_delete(id));
        }

        /// At the cap no read waits.
        #[test]
        fn a_full_overlay_marks_no_delete() {
            let store = CompositionStore::new().with_pending_max(1);
            store.add_namespace(make_ns(10, test_tenant(), test_shard()));
            let [first, second] = [0; 2].map(|_| store.create(test_ns(), vec![], 0).unwrap());
            let at = (test_shard(), SequenceNumber(1));
            store.mark_deleted(first, at.0, at.1).unwrap();
            store.mark_deleted(second, at.0, at.1).unwrap();
            assert!(!store.awaits_delete(second));
        }

        /// I-V2: at the cap a create is refused, not stored: a durable row
        /// would show a write that is not in the log.
        #[test]
        fn a_full_overlay_refuses_and_stores_nothing() {
            let store = CompositionStore::new().with_pending_max(1);
            store.add_namespace(make_ns(10, test_tenant(), test_shard()));
            let first = store.create_volatile(test_ns(), vec![], 0).unwrap();
            let refused = [
                store.create_volatile(test_ns(), vec![], 0).err(),
                store
                    .create_with_name_volatile(test_ns(), "k", None, vec![], 1, &key())
                    .err(),
            ];
            for e in refused {
                assert!(matches!(e, Some(CompositionError::PendingFull)), "{e:?}");
            }
            assert_eq!((store.pending_len(), store.pending_overflows()), (1, 2));
            assert_eq!(store.list_by_namespace(test_ns()).unwrap().len(), 0);
            // Room comes from the hydrator, or from a write whose delta
            // never came.
            store.drain_pending(first);
            let second = store.create_volatile(test_ns(), vec![], 0).unwrap();
            let long_ago = std::time::Instant::now().checked_sub(HELD_WAIT_MAX);
            store.pending.write().get_mut(&second).unwrap().accepted = long_ago;
            // Refused creates do not each search the whole overlay.
            let early = store.create_volatile(test_ns(), vec![], 0);
            assert!(matches!(early, Err(CompositionError::PendingFull)));
            *store.evicted_at.lock() = long_ago;
            store.create_volatile(test_ns(), vec![], 0).unwrap();
            assert!(store.get_written(second).is_err());
        }

        /// A held row may still be refused, so it decides no condition.
        #[test]
        fn a_condition_is_not_judged_on_a_held_row() {
            let store = setup();
            let put =
                |cond| store.create_with_name_volatile(test_ns(), "k", cond, vec![], 0, &key());
            put(None).unwrap();
            put(Some(&IfNoneMatchStar)).unwrap();
            let stored = store.create_with_name(test_ns(), "k", None, vec![], 0, &key());
            stored.unwrap();
            let taken = put(Some(&IfNoneMatchStar));
            assert!(matches!(
                taken,
                Err(CompositionError::PreconditionFailed(_))
            ));
        }

        #[test]
        fn update_sees_pending_row() {
            let store = setup();
            let id = store
                .create_volatile(
                    test_ns(),
                    vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                        [0x01; 32],
                    ))],
                    64,
                )
                .unwrap();

            let v = store
                .update(
                    id,
                    vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                        [0x02; 32],
                    ))],
                    128,
                )
                .unwrap();
            assert_eq!(v, 2);
            let comp = store.get_written(id).unwrap();
            assert_eq!(comp.size, 128);
            assert_eq!(
                comp.chunks,
                vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0x02; 32]
                ))]
            );
            // Still overlay-only — the RMW must not write through.
            assert!(store.with_storage_locked(|s| s.get(id).unwrap()).is_none());
        }

        #[test]
        fn delete_sees_pending_row_and_drops_names() {
            let store = setup();
            let id = store
                .create_with_name_volatile(
                    test_ns(),
                    "k",
                    None,
                    vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                        [0x03; 32],
                    ))],
                    64,
                    &key(),
                )
                .unwrap();

            let res = store.delete(id).unwrap();
            assert!(
                matches!(res, DeleteResult::Removed(chunks) if chunks == vec![ChunkId([0x03; 32])])
            );
            assert!(store.get(id).is_err());
            assert_eq!(store.lookup_by_name(test_ns(), "k", &key()).unwrap(), None);
            assert_eq!(store.pending_len(), 0);
        }

        #[test]
        fn rename_sees_pending_row() {
            let store = setup();
            // Same-shard sibling namespace.
            store.add_namespace(make_ns(11, test_tenant(), test_shard()));
            let target = NamespaceId(uuid::Uuid::from_u128(11));
            let id = store.create_volatile(test_ns(), vec![], 0).unwrap();

            store.rename(id, target).unwrap();
            assert_eq!(store.get_written(id).unwrap().namespace_id, target);
            assert!(store.with_storage_locked(|s| s.get(id).unwrap()).is_none());

            // Cross-shard rename on a pending row → EXDEV (I-L8).
            store.add_namespace(make_ns(
                20,
                test_tenant(),
                ShardId(uuid::Uuid::from_u128(2)),
            ));
            let res = store.rename(id, NamespaceId(uuid::Uuid::from_u128(20)));
            assert!(matches!(res, Err(CompositionError::CrossShardRename(_, _))));
        }
    }
}
