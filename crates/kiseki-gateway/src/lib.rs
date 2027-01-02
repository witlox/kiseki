//! Protocol gateways for Kiseki.
//!
//! Translates NFS and S3 wire protocol requests into operations
//! against views. Reads from views; does not maintain them. Performs
//! gateway-side encryption for protocol-path clients (NFS/S3 clients
//! send plaintext over TLS; gateway encrypts before writing).
//!
//! The build-phases spec (Phase 9) calls for two separate crates:
//! `kiseki-gateway-nfs` and `kiseki-gateway-s3`. We unify into a
//! single crate with feature flags to reduce workspace complexity
//! at this stage. The trait boundary (`GatewayOps`) is the stable
//! contract; the NFS/S3 protocol implementations will be fleshed out
//! when protocol-specific dependencies are integrated.
//!
//! Invariant mapping:
//!   - I-K1, I-K2 — gateway encrypts before writing (no plaintext past boundary)
//!   - I-Auth1 — mTLS on data fabric connections
//!   - I-Auth2 — optional tenant `IdP` second-stage auth

#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod cache_rules;
pub mod delta_codec;
pub mod error;
mod logged_change;
pub mod master_keys;
pub mod mem_gateway;
pub mod metrics;
pub mod ops;
mod perspective;
// Without a protocol only the turns of `mem_gateway::packed` are.
#[cfg_attr(not(any(feature = "nfs", feature = "s3")), allow(dead_code))]
mod places;
pub mod pnfs_security_kernel;
pub mod rates;
pub mod recording;
pub mod tenant_key_cache;
pub mod upload_id;
// Only the file layer uses all of it.
#[cfg(test)]
pub(crate) mod test_keys;
#[cfg_attr(not(feature = "nfs"), allow(dead_code))]
pub mod write_memory;

#[cfg(feature = "nfs")]
pub mod nfs_auth;

#[cfg(feature = "nfs")]
pub mod nfs;

#[cfg(feature = "nfs")]
#[allow(
    missing_docs,
    clippy::must_use_candidate,
    clippy::new_without_default,
    clippy::unwrap_used,
    clippy::map_unwrap_or,
    clippy::assigning_clones
)]
pub mod nfs_dir;

// NFS protocol implementation — internal wire format code.
// Allows for protocol-specific patterns (casts, missing docs on XDR fields).
#[cfg(feature = "nfs")]
#[allow(
    missing_docs,
    clippy::must_use_candidate,
    clippy::new_without_default,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_lossless,
    clippy::doc_markdown,
    clippy::single_match_else,
    clippy::unreadable_literal,
    clippy::needless_pass_by_value,
    clippy::unwrap_used
)]
pub mod nfs3_server;

#[cfg(feature = "nfs")]
#[allow(
    missing_docs,
    clippy::doc_markdown,
    clippy::must_use_candidate,
    clippy::cast_possible_truncation,
    clippy::needless_pass_by_value
)]
pub mod nfs3_mount;

#[cfg(feature = "nfs")]
#[allow(
    missing_docs,
    clippy::doc_markdown,
    clippy::must_use_candidate,
    clippy::new_without_default,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_lossless,
    clippy::unreadable_literal,
    clippy::needless_pass_by_value,
    clippy::unwrap_used,
    clippy::items_after_statements,
    clippy::manual_let_else,
    clippy::struct_field_names,
    clippy::unused_self,
    unused_variables,
    dead_code
)]
pub mod nfs4_server;

#[cfg(feature = "nfs")]
mod nfs4_acl;

#[cfg(feature = "nfs")]
mod nfs_lock;

/// RFC 9289: how a connection begins where there is TLS.
#[cfg(feature = "nfs")]
mod nfs_opening;

/// ADR-059 D3: a Kerberos ticket says who it is.
#[cfg(feature = "nfs")]
pub mod nfs_gss;

/// Who asks on a connection, and how it ends.
#[cfg(feature = "nfs")]
mod nfs_connection;

/// ADR-059 D3: a client's own certificate says who it is.
#[cfg(feature = "nfs")]
pub mod nfs_pass;

/// What an `NFSv4` server remembers of its clients.
#[cfg(feature = "nfs")]
mod nfs4_state;

/// `I-NG7`: what a client asks over NFS leaves its record.
#[cfg(feature = "nfs")]
pub mod nfs_recording;

#[cfg(feature = "nfs")]
#[allow(
    missing_docs,
    clippy::doc_markdown,
    clippy::must_use_candidate,
    clippy::new_without_default,
    clippy::needless_pass_by_value,
    clippy::unwrap_used
)]
pub mod nfs_ops;

#[cfg(feature = "nfs")]
#[allow(missing_docs, clippy::doc_markdown, clippy::unwrap_used)]
pub mod nfs_server;

#[cfg(feature = "nfs")]
#[allow(
    missing_docs,
    clippy::doc_markdown,
    clippy::must_use_candidate,
    clippy::new_without_default,
    clippy::cast_possible_truncation,
    clippy::cast_lossless,
    clippy::cast_possible_wrap
)]
pub mod nfs_xdr;

#[cfg(feature = "nfs")]
pub mod nfs_security;

#[cfg(feature = "nfs")]
pub mod pnfs;

#[cfg(feature = "nfs")]
pub mod pnfs_ds_server;

#[cfg(feature = "nfs")]
pub mod portmap;

#[cfg(feature = "s3")]
pub mod s3;

#[cfg(feature = "s3")]
pub mod s3_auth;

#[cfg(feature = "s3")]
mod s3_body;

#[cfg(feature = "s3")]
mod s3_list;
#[cfg(feature = "s3")]
mod s3_policy;
#[cfg(feature = "s3")]
mod s3_recording;

#[cfg(feature = "s3")]
pub mod s3_identity;

#[cfg(feature = "s3")]
pub mod s3_server;
#[cfg(feature = "s3")]
mod s3_sts;

/// Native gRPC `GatewayDataService` (ADR-042). Off behind the `native`
/// feature so embedded gateway-only consumers don't pay the
/// tonic / kiseki-proto compile cost.
#[cfg(feature = "native")]
pub mod native;

pub use error::GatewayError;
pub use mem_gateway::InMemoryGateway;
pub use ops::{GatewayOps, ReadRequest, ReadResponse, WriteRequest, WriteResponse, WriteSurface};
