//! gRPC service implementations for the control plane.

pub mod authz;
pub mod control_service;
pub mod providers;
pub mod rights;

pub use control_service::ControlGrpc;
