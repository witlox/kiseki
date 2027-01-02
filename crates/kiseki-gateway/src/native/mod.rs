//! Native gRPC `GatewayDataService` (ADR-042).
//!
//! Layout:
//!
//! - [`signing_keys`] — HKDF-derived HMAC keys for the two native-side
//!   token kinds (handle, multipart). Multi-epoch with rotation grace.
//! - [`handle_token`] — POSIX file-handle tokens (§9, I-NG10).
//! - [`multipart_upload_id`] — self-describing multipart upload IDs
//!   (gate-1 round-2 N4).
//! - [`server`] — `ServerImpl` wrapping a `GatewayOps` behind the
//!   tonic-generated `GatewayDataService` trait.
//!
//! Phase 2 of the ADR-042 implementation plan
//! (`specs/implementation/adr-042-native-gateway.md`).

pub mod append_forwarder;
pub mod canonical_san;
pub mod grpc;
pub mod handle_token;
pub mod lease_drain;
mod leases;
pub mod multipart_upload_id;
mod pins;
pub mod posix;
pub mod proxy_client;
mod recording;
pub mod san_interceptor;
mod sealed;
pub mod sealed_link;
pub mod shown;
pub mod signing_keys;
mod stream_cap;
pub mod tcp_framed;
pub mod topology_proto;
pub mod uploads_grpc;

pub mod server;

pub use server::{map_gateway_error, ServerImpl};
pub use signing_keys::SigningKeys;
