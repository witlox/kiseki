//! Control plane for Kiseki.
//!
//! Manages the tenant hierarchy (org -> project -> workload), IAM,
//! policy, placement, compliance tags, federation, and advisory policy.
//!
//! ADR-027: Single-language Rust implementation. This crate depends
//! ONLY on `kiseki-common` and `kiseki-proto` — no data-path crates.
//!
//! Spec: `ubiquitous-language.md`, I-T1..I-T4, `control-plane.feature`.

#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod access_keys;
pub mod advisory_policy;
pub mod cache_policy;
pub mod compression;
pub mod control_audit;
pub mod crypto_boundary;
pub mod error;
pub mod federation;
pub mod first_shards;
pub mod flavor;
#[allow(
    clippy::result_large_err,
    clippy::needless_pass_by_value,
    clippy::unused_async,
    clippy::doc_markdown
)]
pub mod grpc;
pub mod iam;
pub mod idp;
pub mod kept_shards;
pub mod maintenance;
pub mod metrics;
pub mod namespace;
pub mod node_drain_kernel;
pub mod node_lifecycle;
pub mod operation_records;
pub mod own_keys;
pub mod policy;
pub mod policy_text;
pub mod quotas;
pub mod read_pins;
pub mod replication;
pub mod retention;
pub mod rights;
pub mod rights_text;
pub mod shard_topology;
pub mod shard_topology_kernel;
pub mod storage_admin;
pub mod tenant;
pub mod tenant_policy_kernel;
pub mod topology_events;
pub mod unnamed;
