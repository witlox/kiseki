//! Shared Raft type configuration for Kiseki.
//!
//! Defines `KisekiTypeConfig` used by all Raft groups (key manager,
//! log shards, audit shards). Each context defines its own `D`
//! (request) and `R` (response) types, but they share the node
//! identity, entry format, and async runtime.
//!
//! Spec: ADR-007 (key manager HA), I-L2 (log durability).

#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod begin;
pub mod config;
pub mod disk_id;
#[allow(
    missing_docs,
    clippy::len_without_is_empty,
    clippy::must_use_candidate,
    clippy::cast_possible_truncation,
    clippy::unwrap_used,
    clippy::manual_map,
    clippy::io_other_error,
    clippy::map_err_ignore,
    mismatched_lifetime_syntaxes,
    deprecated
)]
pub mod fjall_log_store;
pub mod fsync_coalescer;
pub mod log_metrics;
pub mod log_store;
pub mod mem_transport;
pub mod membership;
pub mod network;
pub mod node;
pub mod peer_disks;
pub mod snapshot_file;
pub mod stand;
pub mod tend;
pub mod voter_changes;

pub use begin::{share_an_address, standing, Beginner, Standing};
pub use config::KisekiRaftConfig;
pub use disk_id::DiskId;
pub use log_store::MemLogStore;
pub use membership::{
    can_remove_safely, quorum_size, validate_membership_change, MembershipAction, MembershipChange,
    MembershipError, MembershipResult,
};
pub use peer_disks::PeerDisks;
pub use stand::{open, voters_change, votes};
pub use tend::{finish_change, seats, Left, Tended};
pub use voter_changes::VoterChanges;
#[allow(
    missing_docs,
    clippy::must_use_candidate,
    clippy::new_without_default,
    clippy::unused_self,
    clippy::doc_markdown,
    clippy::io_other_error,
    clippy::needless_pass_by_value,
    dead_code
)]
pub mod fjall_raft_log_store;
pub use fjall_raft_log_store::FjallRaftLogStore;
#[allow(
    missing_docs,
    clippy::must_use_candidate,
    clippy::new_without_default,
    clippy::cast_possible_truncation,
    clippy::unused_self,
    clippy::doc_markdown,
    clippy::io_other_error,
    clippy::needless_pass_by_value,
    dead_code
)]
pub mod tcp_transport;
pub mod transport_metrics;

pub use fjall_log_store::{FjallLogStore, RecordSealer};
pub use network::{StubNetwork, StubNetworkFactory};
pub use node::{KisekiNode, Topology};
pub use tcp_transport::{
    classify_network_error, max_raft_rpc_size, replication_byte_budget,
    run_single_raft_group_listener, DispatchOutcome, DispatchStatus, NetworkErrorKind,
    RaftRpcListener, RegistryHandle, TcpNetwork, TcpNetworkFactory, MAX_RAFT_RPC_SIZE,
    RAFT_TRANSPORT_PER_PEER_MAX_DEFAULT, RAFT_TRANSPORT_VERSION_V1, RESERVED_VERSION_BYTES,
    WIRE_FRAME_OVERHEAD_RESERVED,
};
