//! gRPC service implementations for the control plane.

mod access_requests;
mod advisory_policy;
pub mod authz;
pub mod cache_policy;
mod compression;
pub mod control_service;
mod crypto_boundary;
mod first_shards;
mod kept_shards;
mod operation_records;
mod organizations;
mod own_keys;
pub mod providers;
mod quotas;
mod read_pins;
pub mod rights;

pub use control_service::ControlGrpc;
