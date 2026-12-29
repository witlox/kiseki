//! Native gRPC `GatewayDataService` (ADR-042).
//!
//! Layout:
//!
//! - [`signing_keys`] — HKDF-derived HMAC keys for the three native-side
//!   token kinds (handle, DEK-fetch, multipart). Multi-epoch with
//!   rotation grace.
//! - [`handle_token`] — POSIX file-handle tokens (§9, I-NG10).
//! - [`dek_fetch_ticket`] — TrustedCompute DEK-fetch tickets (§8).
//! - [`multipart_upload_id`] — self-describing multipart upload IDs
//!   (gate-1 round-2 N4).
//! - [`server`] — `ServerImpl` wrapping a `GatewayOps` behind the
//!   tonic-generated `GatewayDataService` trait.
//!
//! Phase 2 of the ADR-042 implementation plan
//! (`specs/implementation/adr-042-native-gateway.md`).

pub mod append_forwarder;
pub mod canonical_san;
pub mod dek_fetch_ticket;
pub mod grpc;
pub mod handle_token;
pub mod lease_store;
mod leases;
pub mod multipart_upload_id;
mod pins;
pub mod posix;
pub mod proxy_client;
mod recording;
pub mod san_interceptor;
pub mod shown;
pub mod signing_keys;
mod stream_cap;
pub mod tcp_framed;
pub mod topology_proto;

pub mod server;

pub use server::{map_gateway_error, ServerImpl};
pub use signing_keys::SigningKeys;
