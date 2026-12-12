#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Raft cluster + perf state (ADR-037).

use kiseki_common::ids::NodeId;
use std::collections::HashMap;
use std::sync::Arc;

pub struct RaftState {
    pub cluster: Option<kiseki_log::raft::test_cluster::RaftTestCluster>,
    pub write_latencies: Vec<std::time::Duration>,
    pub throughput: Option<(usize, std::time::Duration)>,
    pub single_shard_throughput: Option<(usize, std::time::Duration)>,
    /// Drain orchestrator (ADR-035).
    pub drain_orch: Arc<kiseki_control::node_lifecycle::DrainOrchestrator>,
    pub node_names: HashMap<String, NodeId>,
    pub last_drain_error: Option<String>,
    pub drain_raft: Option<kiseki_log::raft::test_cluster::RaftTestCluster>,
    pub shard_leaders: HashMap<String, String>,
    /// Membership adapter the drain orchestrator drives (ADR-035 §3).
    /// Shared across steps so a `Then` can assert on what the
    /// orchestrator actually asked Raft to do, rather than on state the
    /// step wrote itself.
    pub drain_adapter: super::drain_adapter::RecordingMembershipAdapter,
}

impl RaftState {
    pub fn new() -> Self {
        Self {
            cluster: None,
            write_latencies: Vec::new(),
            throughput: None,
            single_shard_throughput: None,
            drain_orch: Arc::new(kiseki_control::node_lifecycle::DrainOrchestrator::new()),
            node_names: HashMap::new(),
            last_drain_error: None,
            drain_raft: None,
            shard_leaders: HashMap::new(),
            drain_adapter: super::drain_adapter::RecordingMembershipAdapter::default(),
        }
    }
}
