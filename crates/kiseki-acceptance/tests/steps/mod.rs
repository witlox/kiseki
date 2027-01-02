#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Step definitions for Kiseki acceptance tests.
//!
//! Only steps with REAL behavioral assertions are defined here.
//! Undefined steps show as "skipped" in cucumber output — that's
//! our honest backlog of unimplemented behavior.

pub mod admin;
pub mod advisory;
pub mod advisory_policy;
pub mod auth;
pub mod backup;
pub mod block;
pub mod break_glass;
pub mod by_itself;
pub mod cache_policy;
pub mod chunk;
pub mod client;
pub mod client_cache;
pub mod client_keys;
#[cfg(target_os = "linux")]
pub mod client_mount;
pub mod clocks;
pub mod cluster;
pub mod cluster_harness;
pub mod composition;
pub mod compression;
pub mod control;
pub mod crypto;
pub mod device;
pub mod disk_out;
pub mod drain_queue;
pub mod drain_raft;
pub mod ec;
pub mod first_shards;
pub mod forced_removal;
pub mod full_disk;
pub mod gateway;
pub mod harness;
pub mod helpers;
pub mod identity;
pub mod kept;
pub mod keyserver_fixture;
pub mod leases;
pub mod log;
pub mod lost_disk;
pub mod maintenance;
pub mod mtls_certs;
pub mod multi_node;
pub mod multi_node_admin;
pub mod native_gateway;
pub mod native_posix;
pub mod nfs_integration;
pub mod nfs_multi_node;
pub mod once;
pub mod onlookers;
pub mod operational;
pub mod organizations;
pub mod own_key;
pub mod pnfs;
pub mod ports;
pub mod pq_tls;
pub mod protocol;
pub mod quotas;
pub mod raft;
pub mod read_pins;
pub mod restart_recovery;
pub mod retired_keys;
pub mod s3_keys;
pub mod sealed_link;
pub mod shred_retention;
pub mod small_file;
pub mod smoke;
pub mod split;
pub mod staging;
pub mod telemetry;
pub mod view;
pub mod votes;
