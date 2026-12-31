//! Composition context for Kiseki.
//!
//! A composition is a tenant-scoped metadata structure describing how
//! to assemble chunks into a coherent data unit (file or object).
//! Stored as a sequence of deltas in the Log, reconstructed by replay.
//!
//! Invariant mapping:
//!   - I-X1 — composition belongs to exactly one tenant
//!   - I-X2 — chunks respect tenant dedup policy
//!   - I-X3 — mutation history fully reconstructible from deltas
//!   - I-L5 — composition not visible until finalize (multipart)
//!   - I-L8 — cross-shard rename returns EXDEV

#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod base_transfer;
pub mod composition;
pub mod error;
pub mod hydration_signal;
pub mod hydrator;
pub mod hydrator_registry;
pub mod leased;
pub mod log_bridge;
pub mod look;
pub mod metrics;
pub mod multipart;
pub mod namespace;
pub mod naming;
pub mod node;
pub mod persistent;
pub mod pinned;
pub mod rights;
pub mod room;
pub mod sealing;

pub use composition::{
    composition_hash_key, crosses_shard_consensus_domain, decode_composition_create_payload,
    decode_composition_delete_payload, decode_composition_update_payload,
    decode_namespace_create_payload, describe_object, encode_composition_create_payload,
    encode_composition_delete_payload, encode_composition_update_payload, encode_flush_payload,
    encode_named_change, encode_namespace_create_payload, encode_node_create_payload, Composition,
    CompositionOps, DeleteResult, COMPOSITION_CREATE_PAYLOAD_PREFIX_LEN,
    COMPOSITION_DELETE_PAYLOAD_LEN, COMPOSITION_UPDATE_PAYLOAD_LEN, INLINE_DATA_THRESHOLD,
    NAMESPACE_CREATE_PAYLOAD_LEN,
};
pub use error::CompositionError;
pub use hydrator::CompositionHydrator;
pub use hydrator_registry::{HydratorRegistry, RebuildReport};
pub use multipart::{MultipartState, MultipartUpload};
pub use namespace::{ComplianceTag, Namespace};
