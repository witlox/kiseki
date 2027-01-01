//! openraft integration for the Log context.
//!
//! Per-shard Raft groups. Each shard gets its own log store and
//! state machine. Pattern follows `kiseki-keymanager/src/raft/`.

mod last_about;
#[allow(missing_docs)]
pub mod log_store;
#[allow(missing_docs)]
pub mod network;
#[allow(missing_docs)]
pub mod openraft_store;
#[allow(missing_docs)]
pub mod state_machine;
pub mod test_cluster;
pub mod types;

pub use log_store::{ShardFjallLogStore, ShardMemLogStore};
pub use network::StubNetworkFactory;
pub use openraft_store::OpenRaftLogStore;
pub use state_machine::ShardStateMachine;
pub use types::LogTypeConfig;

/// #342: a shard's Raft membership as one node sees it, for the drain
/// planner (`kiseki-server`). Node ids are Raft node ids.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MembershipView {
    /// The node reading the view.
    pub local: u64,
    /// The current leader, if known.
    pub leader: Option<u64>,
    /// Voters.
    pub voters: std::collections::BTreeSet<u64>,
    /// Learners (members that do not vote).
    pub learners: std::collections::BTreeSet<u64>,
    /// Replicated log index per follower or learner (leader only).
    pub matched: std::collections::BTreeMap<u64, u64>,
    /// The local node's last applied log index.
    pub committed: u64,
    /// A change of the members is half made.
    pub joint: bool,
}
