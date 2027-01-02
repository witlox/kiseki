//! Prometheus metrics for the control-plane Raft group (ADR-033 §4).
//!
//! 6 metrics give operators visibility into the cluster-wide
//! topology mutation path:
//!
//! 1. `kiseki_cluster_control_submit_total{op, outcome}` — count of
//!    `client_write` calls per `ControlCommand` variant + outcome.
//! 2. `kiseki_cluster_control_submit_duration_seconds{op}` — submit
//!    latency including replication + apply on the leader.
//! 3. `kiseki_cluster_control_apply_total{op}` — count of state-
//!    machine applies per command variant. Sum across replicas
//!    should be `submit_count × replica_count`.
//! 4. `kiseki_cluster_control_apply_hook_duration_seconds{op}` —
//!    how long the per-replica apply hook takes (`create_shard`
//!    on every node is the heavy part).
//! 5. `kiseki_cluster_control_namespaces` — gauge of namespaces
//!    in the local state machine. Same value on every replica
//!    once consensus has converged.
//! 6. `kiseki_cluster_control_leader_forwarded_total{op}` — count
//!    of admin RPCs that this node forwarded to the cluster
//!    leader because it was a follower at the time.
//!
//! All `kiseki_cluster_control_*`-prefixed so they sort cleanly
//! alongside `kiseki_raft_transport_*` and `kiseki_gateway_*`.

use std::time::Duration;

use prometheus::{HistogramOpts, HistogramVec, IntCounterVec, IntGauge, Opts, Registry};

/// Op label values for the per-command counters / histograms.
pub mod op {
    /// `ControlCommand::CreateNamespace`.
    pub const CREATE_NAMESPACE: &str = "create_namespace";
    /// `ControlCommand::RecordSplit`.
    pub const RECORD_SPLIT: &str = "record_split";
    /// `ControlCommand::RecordMerge`.
    pub const RECORD_MERGE: &str = "record_merge";
    /// `ControlCommand::PrepareMerge`.
    pub const PREPARE_MERGE: &str = "prepare_merge";
    /// `ControlCommand::AbandonMerge`.
    pub const ABANDON_MERGE: &str = "abandon_merge";
    /// ADR-049 `ControlCommand::UpsertNodeInventory`.
    pub const UPSERT_NODE_INVENTORY: &str = "upsert_node_inventory";
    /// ADR-049 `ControlCommand::SetPlacementPolicy`.
    pub const SET_PLACEMENT_POLICY: &str = "set_placement_policy";
    /// ADR-049 `ControlCommand::SetWorkloadParams`.
    pub const SET_WORKLOAD_PARAMS: &str = "set_workload_params";
    /// ADR-035 `ControlCommand::SetNodeDraining`.
    pub const SET_NODE_DRAINING: &str = "set_node_draining";
    /// ADR-035 phase 3 `ControlCommand::SetNodeEvicted`.
    pub const SET_NODE_EVICTED: &str = "set_node_evicted";
    /// `SetRetentionHold` (D28e).
    pub const SET_RETENTION_HOLD: &str = "set_retention_hold";
    /// `ReleaseRetentionHold` (D28e).
    pub const RELEASE_RETENTION_HOLD: &str = "release_retention_hold";
    /// `RecordAccessRequest` (I-T4).
    pub const RECORD_ACCESS_REQUEST: &str = "record_access_request";
    /// `AnswerAccessRequest` (I-T4).
    pub const ANSWER_ACCESS_REQUEST: &str = "answer_access_request";
    /// `SetClusterProfile` (the per-cluster deployment profile).
    pub const SET_CLUSTER_PROFILE: &str = "set_cluster_profile";
    /// `RecordTenantTags` (I-K9).
    pub const RECORD_TENANT_TAGS: &str = "record_tenant_tags";
    /// `RecordAccessKey` (ADR-058).
    pub const RECORD_ACCESS_KEY: &str = "record_access_key";
    /// `RevokeAccessKey` (ADR-058).
    pub const REVOKE_ACCESS_KEY: &str = "revoke_access_key";
    /// `SetNamespaceRights` (ADR-059).
    pub const SET_NAMESPACE_RIGHTS: &str = "set_namespace_rights";
    /// `SetTenantRights` (ADR-059).
    pub const SET_TENANT_RIGHTS: &str = "set_tenant_rights";
    /// `SetTenantProviders` (ADR-059).
    pub const SET_TENANT_PROVIDERS: &str = "set_tenant_providers";
    /// `SetTenantServices` (ADR-059).
    pub const SET_TENANT_SERVICES: &str = "set_tenant_services";
    /// `ProposeForcedRemoval` (ADR-047 R3-13).
    pub const PROPOSE_FORCED_REMOVAL: &str = "propose_forced_removal";
    /// `AnswerForcedRemoval` (ADR-047 R3-13).
    pub const ANSWER_FORCED_REMOVAL: &str = "answer_forced_removal";
    /// `SetOperationRecords` (`I-NG7`).
    pub const SET_OPERATION_RECORDS: &str = "set_operation_records";
    /// `SetLongestPin` (`I-V4`).
    pub const SET_LONGEST_PIN: &str = "set_longest_pin";
    /// `SetAdvisoryPolicy` (ADR-021 §14).
    pub const SET_ADVISORY_POLICY: &str = "set_advisory_policy";
    /// `SetQuota` (`I-T2`).
    pub const SET_QUOTA: &str = "set_quota";
    /// `SetSplitsByItself` (`I-L6`).
    pub const SET_SPLITS_BY_ITSELF: &str = "set_splits_by_itself";
    /// `CloseMerged` (ADR-034 §2b).
    pub const CLOSE_MERGED: &str = "close_merged";
    /// `SetMaintenance` (`I-O6`).
    pub const SET_MAINTENANCE: &str = "set_maintenance";
    /// `SetMergesByItself` (`I-L13`).
    pub const SET_MERGES_BY_ITSELF: &str = "set_merges_by_itself";
    /// `KeepShards` (`I-L13`).
    pub const KEEP_SHARDS: &str = "keep_shards";
    /// `SetShardBounds` (`I-L10`).
    pub const SET_SHARD_BOUNDS: &str = "set_shard_bounds";
    /// `SetCachePolicy` (`I-CC9`).
    pub const SET_CACHE_POLICY: &str = "set_cache_policy";
    /// `RecordKeyShare` (ADR-028).
    pub const RECORD_KEY_SHARE: &str = "record_key_share";
    /// `SetCompression` (`I-K14`).
    pub const SET_COMPRESSION: &str = "set_compression";
    /// `SetCryptoBoundary` (`I-NG6c`).
    pub const SET_CRYPTO_BOUNDARY: &str = "set_crypto_boundary";
    /// `CreateOrganization` (ADR-025).
    pub const CREATE_ORGANIZATION: &str = "create_organization";
    /// `RecordKeyCount` (ADR-003 Rev 3).
    pub const RECORD_KEY_COUNT: &str = "record_key_count";
    /// `MakeNamespace` (ADR-059).
    pub const MAKE_NAMESPACE: &str = "make_namespace";
    /// `SetReadStaleness` (I-CS2).
    pub const SET_READ_STALENESS: &str = "set_read_staleness";
    /// `PrepareSplit` (I-L17).
    pub const PREPARE_SPLIT: &str = "prepare_split";
    /// `AbandonSplit` (I-L17).
    pub const ABANDON_SPLIT: &str = "abandon_split";
}

/// Outcome label values for `kiseki_cluster_control_submit_total`.
pub mod outcome {
    /// `client_write` returned `Ok` and the entry committed.
    pub const OK: &str = "ok";
    /// `client_write` returned a "forward to leader" error.
    /// Sustained values during steady state indicate a leadership
    /// flap or a misconfigured admin client always landing on a
    /// follower (the admin RPC handler now forwards, so this
    /// label should only spike during election windows).
    pub const FORWARD: &str = "forward";
    /// Any other error. Includes "no leader" during election —
    /// the BDD `@leader-change` scenarios stress this.
    pub const ERROR: &str = "error";
}

/// 6-metric struct registered with the global prometheus
/// registry once at runtime startup. Cloned into the relevant
/// call sites: `OpenRaftControlStore::submit`, the state machine
/// apply path, and the storage-admin forwarding helpers.
#[derive(Clone)]
pub struct ClusterControlMetrics {
    /// Submit count by op + outcome.
    pub submit_total: IntCounterVec,
    /// Submit latency histogram (seconds) by op.
    pub submit_duration: HistogramVec,
    /// State-machine apply count by op (per-replica).
    pub apply_total: IntCounterVec,
    /// Apply-hook duration histogram (seconds) by op.
    pub apply_hook_duration: HistogramVec,
    /// Number of namespaces currently in the local state machine.
    pub namespaces: IntGauge,
    /// Commands that the control plane's leader took from this node, by op.
    pub leader_forwarded_total: IntCounterVec,
}

impl ClusterControlMetrics {
    /// Build all 6 metrics and register them with `registry`.
    ///
    /// # Errors
    /// Returns `prometheus::Error` on name collisions.
    pub fn register(registry: &Registry) -> Result<Self, prometheus::Error> {
        let submit_total = IntCounterVec::new(
            Opts::new(
                "kiseki_cluster_control_submit_total",
                "Control-plane Raft submit count by op and outcome.",
            ),
            &["op", "outcome"],
        )?;
        registry.register(Box::new(submit_total.clone()))?;

        let submit_duration = HistogramVec::new(
            HistogramOpts::new(
                "kiseki_cluster_control_submit_duration_seconds",
                "Control-plane Raft submit latency (replication + apply) by op.",
            )
            // Submits should land in 1-100 ms on a healthy cluster;
            // wider tail than the per-shard transport because the
            // apply hook does real work (create_shard on every
            // replica).
            .buckets(vec![
                0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
            ]),
            &["op"],
        )?;
        registry.register(Box::new(submit_duration.clone()))?;

        let apply_total = IntCounterVec::new(
            Opts::new(
                "kiseki_cluster_control_apply_total",
                "State-machine apply count by op (per-replica).",
            ),
            &["op"],
        )?;
        registry.register(Box::new(apply_total.clone()))?;

        let apply_hook_duration = HistogramVec::new(
            HistogramOpts::new(
                "kiseki_cluster_control_apply_hook_duration_seconds",
                "Per-replica apply hook duration by op.",
            )
            .buckets(vec![
                0.0001, 0.0005, 0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0,
            ]),
            &["op"],
        )?;
        registry.register(Box::new(apply_hook_duration.clone()))?;

        let namespaces = IntGauge::new(
            "kiseki_cluster_control_namespaces",
            "Namespaces currently tracked in this replica's control-plane state machine.",
        )?;
        registry.register(Box::new(namespaces.clone()))?;

        let leader_forwarded_total = IntCounterVec::new(
            Opts::new(
                "kiseki_cluster_control_leader_forwarded_total",
                "Admin RPCs forwarded to the control-plane leader because this node was a follower.",
            ),
            &["op"],
        )?;
        registry.register(Box::new(leader_forwarded_total.clone()))?;

        Ok(Self {
            submit_total,
            submit_duration,
            apply_total,
            apply_hook_duration,
            namespaces,
            leader_forwarded_total,
        })
    }

    /// Record one submit completion.
    pub fn record_submit(&self, op: &str, outcome: &str, dur: Duration) {
        self.submit_total.with_label_values(&[op, outcome]).inc();
        self.submit_duration
            .with_label_values(&[op])
            .observe(dur.as_secs_f64());
    }

    /// Record one state-machine apply.
    pub fn record_apply(&self, op: &str) {
        self.apply_total.with_label_values(&[op]).inc();
    }

    /// Record an apply-hook duration sample.
    pub fn record_hook_duration(&self, op: &str, dur: Duration) {
        self.apply_hook_duration
            .with_label_values(&[op])
            .observe(dur.as_secs_f64());
    }

    /// Record a command that the control plane's leader took from this node.
    pub fn record_forwarded(&self, op: &str) {
        self.leader_forwarded_total.with_label_values(&[op]).inc();
    }

    /// Map a `ControlCommand` to its `op` label.
    #[must_use]
    pub fn op_label(cmd: &super::ControlCommand) -> &'static str {
        match cmd {
            super::ControlCommand::CreateNamespace { .. } => op::CREATE_NAMESPACE,
            super::ControlCommand::RecordSplit { .. } => op::RECORD_SPLIT,
            super::ControlCommand::RecordMerge { .. } => op::RECORD_MERGE,
            super::ControlCommand::PrepareMerge { .. } => op::PREPARE_MERGE,
            super::ControlCommand::AbandonMerge { .. } => op::ABANDON_MERGE,
            super::ControlCommand::UpsertNodeInventory { .. } => op::UPSERT_NODE_INVENTORY,
            super::ControlCommand::SetPlacementPolicy { .. } => op::SET_PLACEMENT_POLICY,
            super::ControlCommand::SetWorkloadParams { .. } => op::SET_WORKLOAD_PARAMS,
            super::ControlCommand::SetNodeDraining { .. } => op::SET_NODE_DRAINING,
            super::ControlCommand::SetNodeEvicted { .. } => op::SET_NODE_EVICTED,
            super::ControlCommand::SetRetentionHold { .. } => op::SET_RETENTION_HOLD,
            super::ControlCommand::ReleaseRetentionHold { .. } => op::RELEASE_RETENTION_HOLD,
            super::ControlCommand::RecordAccessRequest { .. } => op::RECORD_ACCESS_REQUEST,
            super::ControlCommand::AnswerAccessRequest { .. } => op::ANSWER_ACCESS_REQUEST,
            super::ControlCommand::SetClusterProfile { .. } => op::SET_CLUSTER_PROFILE,
            super::ControlCommand::RecordTenantTags { .. } => op::RECORD_TENANT_TAGS,
            super::ControlCommand::SetReadStaleness { .. } => op::SET_READ_STALENESS,
            super::ControlCommand::RecordAccessKey { .. } => op::RECORD_ACCESS_KEY,
            super::ControlCommand::RevokeAccessKey { .. } => op::REVOKE_ACCESS_KEY,
            super::ControlCommand::SetNamespaceRights { .. } => op::SET_NAMESPACE_RIGHTS,
            super::ControlCommand::MakeNamespace { .. } => op::MAKE_NAMESPACE,
            super::ControlCommand::SetTenantRights { .. } => op::SET_TENANT_RIGHTS,
            super::ControlCommand::SetTenantProviders { .. } => op::SET_TENANT_PROVIDERS,
            super::ControlCommand::SetTenantServices { .. } => op::SET_TENANT_SERVICES,
            super::ControlCommand::SetLongestPin { .. } => op::SET_LONGEST_PIN,
            super::ControlCommand::SetAdvisoryPolicy { .. } => op::SET_ADVISORY_POLICY,
            super::ControlCommand::SetCompression { .. } => op::SET_COMPRESSION,
            super::ControlCommand::SetCryptoBoundary { .. } => op::SET_CRYPTO_BOUNDARY,
            super::ControlCommand::SetQuota { .. } => op::SET_QUOTA,
            super::ControlCommand::CreateOrganization { .. } => op::CREATE_ORGANIZATION,
            super::ControlCommand::SetSplitsByItself { .. } => op::SET_SPLITS_BY_ITSELF,
            super::ControlCommand::CloseMerged { .. } => op::CLOSE_MERGED,
            super::ControlCommand::SetMaintenance { .. } => op::SET_MAINTENANCE,
            super::ControlCommand::SetMergesByItself { .. } => op::SET_MERGES_BY_ITSELF,
            super::ControlCommand::KeepShards { .. } => op::KEEP_SHARDS,
            super::ControlCommand::SetShardBounds { .. } => op::SET_SHARD_BOUNDS,
            super::ControlCommand::SetCachePolicy { .. } => op::SET_CACHE_POLICY,
            super::ControlCommand::RecordKeyShare { .. } => op::RECORD_KEY_SHARE,
            super::ControlCommand::RecordKeyCount { .. } => op::RECORD_KEY_COUNT,
            super::ControlCommand::SetOperationRecords { .. } => op::SET_OPERATION_RECORDS,
            super::ControlCommand::ProposeForcedRemoval { .. } => op::PROPOSE_FORCED_REMOVAL,
            super::ControlCommand::AnswerForcedRemoval { .. } => op::ANSWER_FORCED_REMOVAL,
            super::ControlCommand::PrepareSplit { .. } => op::PREPARE_SPLIT,
            super::ControlCommand::AbandonSplit { .. } => op::ABANDON_SPLIT,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_register_and_record_round_trip() {
        let reg = Registry::new();
        let m = ClusterControlMetrics::register(&reg).expect("register ok");

        m.record_submit(op::RECORD_SPLIT, outcome::OK, Duration::from_millis(5));
        m.record_apply(op::RECORD_SPLIT);
        m.record_hook_duration(op::RECORD_SPLIT, Duration::from_micros(150));
        m.record_forwarded(op::RECORD_SPLIT);
        m.namespaces.set(2);

        assert_eq!(
            m.submit_total
                .with_label_values(&[op::RECORD_SPLIT, outcome::OK])
                .get(),
            1,
        );
        assert_eq!(
            m.apply_total.with_label_values(&[op::RECORD_SPLIT]).get(),
            1
        );
        assert_eq!(
            m.leader_forwarded_total
                .with_label_values(&[op::RECORD_SPLIT])
                .get(),
            1,
        );
        assert_eq!(m.namespaces.get(), 2);

        // /metrics gather pulls all 6 metric families.
        let names: std::collections::HashSet<_> =
            reg.gather().iter().map(|f| f.name().to_owned()).collect();
        for expected in &[
            "kiseki_cluster_control_submit_total",
            "kiseki_cluster_control_submit_duration_seconds",
            "kiseki_cluster_control_apply_total",
            "kiseki_cluster_control_apply_hook_duration_seconds",
            "kiseki_cluster_control_namespaces",
            "kiseki_cluster_control_leader_forwarded_total",
        ] {
            assert!(
                names.contains(*expected),
                "metric {expected} not registered",
            );
        }
    }

    #[test]
    fn double_register_returns_error_not_panic() {
        let reg = Registry::new();
        let _m1 = ClusterControlMetrics::register(&reg).expect("first");
        let m2 = ClusterControlMetrics::register(&reg);
        assert!(m2.is_err(), "second register on the same registry must Err");
    }
}
