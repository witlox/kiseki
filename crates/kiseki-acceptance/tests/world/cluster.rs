#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Per-scenario state for `@multi-node` cluster steps.
//!
//! The 3-node cluster itself is a process-level singleton (see
//! `steps::cluster_harness`). This struct holds only the values a
//! single scenario needs to flow between its `When` and `Then` steps:
//! which bucket/key was written, what bytes went in, what ETag came
//! back, and any error captured for negative assertions.

#[derive(Default)]
pub struct ClusterState {
    pub bucket: Option<String>,
    pub key: Option<String>,
    pub expected_body: Option<Vec<u8>>,
    /// What was written there before, if the last write replaced something.
    pub replaced_body: Option<Vec<u8>>,
    pub last_etag: Option<String>,
    pub last_error: Option<String>,
    /// Quorum-error sightings during a scenario — the scenario "the
    /// server did not report quorum errors" asserts this stays empty.
    pub quorum_errors: Vec<String>,
    /// Node id of the leader that was killed mid-scenario, if any.
    pub killed_leader: Option<u64>,
    /// Node ids killed by `Nfollower nodes are killed` — used by the EC
    /// failure-injection scenarios (kill 3 of 5 followers on a 6-node
    /// cluster). Restart-and-rejoin runs at scenario teardown via the
    /// `the killed nodes are restarted and rejoin the cluster` step.
    pub killed_nodes: Vec<u64>,
    /// Per-metric baselines snapshotted at scenario entry. Cluster
    /// singletons are shared across scenarios, so absolute counter
    /// asserts ("ticked at least 1") would be polluted by anything an
    /// earlier scenario incremented. Keyed by `node-{id}/<metric_label>`.
    pub metric_baselines: std::collections::BTreeMap<String, f64>,
    /// Records of any failed PUT/GET round-trips collected during a
    /// multi-cycle scenario — populated by `when_n_put_get_cycles`.
    /// The matching `then` step asserts this stays empty so the test
    /// fails on the first cycle that surfaces an issue (e.g. an
    /// AEAD verification miss on a single follower).
    pub round_trip_failures: Vec<String>,
    /// Free-form scratch state shared across the When/Then steps of
    /// a single multi-node scenario. Used when a scenario needs to
    /// pass values that don't fit the typed fields above (e.g. the
    /// pNFS LAYOUTGET scenario stashing the new composition's UUID
    /// and the parsed netaddr list).
    pub name_index_state: std::collections::HashMap<String, String>,
    /// What the clients of the leader-kill scenario were told (`I-L16`).
    pub once_told: std::collections::BTreeMap<String, crate::steps::once::Known>,
    /// Who looks at the voters while a node drains (`I-SF4`).
    pub voter_watch: Option<crate::steps::drain_queue::Watch>,
    /// Owned lock on the cluster, held for the lifetime of the
    /// scenario. cucumber-rs runs scenarios concurrently by default
    /// and our destructive ops (`kill_node`) would interleave
    /// catastrophically with non-destructive ones if every step
    /// individually re-locked. The Given step takes this lock; the
    /// World's Drop releases it so the next scenario gets a clean
    /// (post-restart-if-any) cluster.
    pub cluster_guard:
        Option<tokio::sync::OwnedMutexGuard<crate::steps::cluster_harness::ClusterHarness>>,
    /// I-A7: the access requests a scenario made.
    pub access_request_ids: Vec<String>,
    /// I-A7: `(tenant, project)` ids of the tenants a scenario created.
    pub tenant_projects: Vec<(String, String)>,
    /// D28e: the chunk ids of a composition, recorded before it is
    /// deleted so later steps can look for them on every node.
    pub recorded_chunks: Vec<String>,
    /// The read pin that a client has made (`I-V4`).
    pub read_pin: Option<uuid::Uuid>,
    /// What a client has that takes leases on files (`I-NG10`).
    pub leases: crate::steps::leases::Leases,
}
