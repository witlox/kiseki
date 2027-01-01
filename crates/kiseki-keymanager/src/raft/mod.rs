//! openraft integration for the key manager.
//!
//! Separates log storage (`KeyLogStore`) from state machine
//! (`KeyStateMachine`) per openraft architecture. Both are in-memory
//! for now — production will add persistence.

// Internal raft plumbing — docs on pub items only.
#[allow(missing_docs)]
pub mod at_rest;
pub mod log_store;
#[allow(missing_docs)]
pub mod network;
#[allow(missing_docs)]
pub mod openraft_store;
pub(crate) mod slots;
#[allow(missing_docs)]
pub mod state_machine;
pub mod types;

pub use at_rest::KeyLogSealer;
pub use log_store::KeyLogStore;
pub use network::StubNetworkFactory;
pub use openraft_store::{KeyGroupStorage, KeyGroupTls, OpenRaftKeyStore};
pub use state_machine::KeyStateMachine;
pub use types::KeyTypeConfig;
