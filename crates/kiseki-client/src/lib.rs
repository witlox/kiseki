//! Native client for Kiseki.
//!
//! Runs in workload processes on compute nodes. Exposes POSIX (FUSE)
//! and native API. Performs client-side tenant-layer encryption —
//! plaintext never leaves the workload process. Discovers shards/views/
//! gateways dynamically from the data fabric (ADR-008).
//!
//! Invariant mapping:
//!   - I-K1, I-K2 — client encrypts before sending (no plaintext on wire)
//!   - I-Auth1 — mTLS with Cluster CA for data fabric connections

#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod advisory;
pub mod batching;
pub mod client_cache_kernel;
#[cfg(feature = "native")]
pub mod cluster;
pub mod discovery;
#[cfg(target_os = "linux")]
#[cfg_attr(not(feature = "fuse"), allow(dead_code))]
pub mod disk_cache;
pub mod error;
pub mod file_rights;
#[cfg(all(target_os = "linux", feature = "native"))]
pub mod files;
#[cfg(feature = "fuse")]
#[allow(missing_docs, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub mod fuse_daemon;
#[allow(missing_docs)]
pub mod fuse_fs;
pub(crate) mod interrupt;
pub mod key_watch;
#[allow(unsafe_code)] // implements `GlobalAlloc`
pub mod overwriting_alloc;
#[cfg(target_os = "linux")]
pub mod pool;
pub mod posix;
pub mod prefetch;
#[cfg(all(target_os = "linux", feature = "native"))]
#[allow(unsafe_code)] // pthread_sigmask(3)
pub(crate) mod quiet;
#[allow(unsafe_code)] // flock on Unix for pool handoff
pub mod transport_select;
#[cfg_attr(not(feature = "fuse"), allow(dead_code))]
pub(crate) mod versions;

#[cfg(feature = "remote-http")]
pub mod remote_http;

#[cfg(feature = "remote-nfs")]
#[allow(missing_docs, clippy::cast_possible_truncation)]
pub mod remote_nfs;

#[cfg(feature = "native")]
pub mod native;

/// `GatewayOps` adapter over the ADR-042 TCP-framed-postcard binding.
/// FUSE / NFS / S3 callers consume `GatewayOps`; this lets them ride
/// the native binding the same way `remote_http` lets them ride S3.
#[cfg(feature = "native")]
pub mod native_remote;
#[cfg(feature = "native")]
pub mod nfs_certificate;
#[cfg(feature = "native")]
pub mod object_reader;
#[cfg(feature = "native")]
pub mod sealed_link;
#[cfg(feature = "native")]
pub mod tls_files;
#[cfg(feature = "native")]
pub mod token_file;

/// Bench driver — drives PUT/GET against an externally-running
/// kiseki cluster. The `kiseki-client bench` subcommand uses this
/// (see [`crate::bench::run`]). Only compiled when at least one of
/// `native` or `remote-http` is enabled.
#[cfg(any(feature = "native", feature = "remote-http"))]
pub mod bench;

#[allow(unsafe_code)]
pub mod ffi_kernel;

/// I-CC12: nothing that a tenant wrote or read stays in freed memory. The program that loads the
/// library keeps its own allocator for what is its own.
#[cfg(any(feature = "ffi", feature = "python"))]
#[global_allocator]
static ALLOC: overwriting_alloc::Overwriting<std::alloc::System> =
    overwriting_alloc::Overwriting(std::alloc::System);

#[cfg(feature = "ffi")]
#[allow(missing_docs, unsafe_code, clippy::missing_safety_doc)]
pub mod ffi;

#[cfg(feature = "python")]
pub mod python;

/// Has rustls take AWS-LC, as `reqwest` asks for and as one provider of two has to be chosen. One
/// that the program has chosen stays.
#[cfg(any(feature = "native", feature = "remote-http"))]
pub(crate) fn choose_tls() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

pub use error::ClientError;
