//! openraft integration for the Audit context.
//!
//! Append-only state machine (I-A1). Per-tenant Raft groups.

mod ages;
#[allow(missing_docs)]
pub mod log_store;
#[allow(missing_docs)]
pub mod network;
#[allow(missing_docs)]
pub mod openraft_store;
mod receiver;
#[allow(missing_docs)]
pub mod state_machine;
pub mod types;

pub use ages::{
    Age, EventsDue, Overdue, RemoveEvents, Stays, EVENTS_KEPT_LEAST_MS, EVENTS_KEPT_MOST_MS,
    EVENTS_KEPT_MS, EVENT_REMOVALS, HIPAA_KEPT_MS,
};
pub use log_store::AuditLogStore;
pub use network::StubNetworkFactory;
pub use openraft_store::{
    initial_members, AppendFromError, AppendedFrom, OpenRaftAuditStore, StoredMembership,
};
pub use receiver::{EventTold, EventsTold, EVENTS_AT_ONCE};
pub use state_machine::AuditStateMachine;
pub use types::AuditTypeConfig;
