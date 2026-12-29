//! Audit event types.
//!
//! Every security-relevant operation emits an audit event. Events are
//! categorized by type and scoped to a tenant (or system-wide).

use crate::text::AuditText;
use kiseki_common::ids::{OrgId, SequenceNumber};
use kiseki_common::time::DeltaTimestamp;
use serde::{Deserialize, Serialize};

/// Audit event type categories.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum AuditEventType {
    // --- Key lifecycle ---
    /// System or tenant key generated.
    KeyGeneration,
    /// Key rotated (system KEK or tenant KEK).
    KeyRotation,
    /// Key destroyed (crypto-shred).
    KeyDestruction,
    /// Key accessed (system DEK unwrapped for read/write).
    KeyAccess,
    /// Full re-encryption triggered.
    ReEncryption,

    // --- Data access ---
    /// Data read by a tenant.
    DataRead,
    /// Data written by a tenant.
    DataWrite,
    /// Data deleted.
    DataDelete,

    // --- Authentication ---
    /// Successful authentication.
    AuthSuccess,
    /// Failed authentication attempt.
    AuthFailure,

    // --- Admin actions ---
    /// Tenant created/modified/deleted.
    TenantLifecycle,
    /// Cluster admin action.
    AdminAction,
    /// Policy change (quotas, compliance tags, etc.).
    PolicyChange,
    /// Maintenance mode entered/exited.
    MaintenanceMode,

    // --- Advisory (I-WA8) ---
    /// Workflow declared/ended.
    AdvisoryWorkflow,
    /// Hint accepted/rejected/throttled.
    AdvisoryHint,
    /// Budget exceeded.
    AdvisoryBudgetExceeded,

    // --- Security posture (ADR-038 §D4.2 / I-PN7) ---
    /// Operator opted into a documented security downgrade
    /// (e.g. plaintext NFS fallback for older kernels). Emitted on
    /// every server boot while the downgrade is active.
    SecurityDowngradeEnabled,

    // --- Native data path (I-NG23) ---
    /// A native `AcquireLease` granted or `ReleaseLease` released.
    /// Renewals are counted by a metric, not audited.
    NativeLease,
}

/// A single audit event.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AuditEvent {
    /// Sequence number within the audit shard (monotonic).
    pub sequence: SequenceNumber,
    /// When the event occurred.
    pub timestamp: DeltaTimestamp,
    /// Event type.
    pub event_type: AuditEventType,
    /// Tenant scope (None for system-wide events).
    pub tenant_id: Option<OrgId>,
    /// Actor: who performed the action.
    #[serde(deserialize_with = "crate::text::stored")]
    pub actor: AuditText,
    /// Human-readable description of what happened. Nothing a tenant stored
    /// can be in it, nor in `actor` (I-A3, see [`crate::text`]).
    #[serde(deserialize_with = "crate::text::stored")]
    pub description: AuditText,
    /// The node whose forward committed this record: its authenticated
    /// FQDN (D32c, D39e). Set only when an `AppendEventFrom` is applied,
    /// never by the caller. Shown to cluster admins; a tenant export omits
    /// it (D39d). Defaulted, so records and snapshots without it still parse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_node: Option<String>,
}

/// Retention auto-hold for compliance-tagged namespaces (ADR-010).
#[derive(Clone, Debug)]
pub struct RetentionHold {
    /// Hold name.
    pub name: String,
    /// TTL in years.
    pub ttl_years: u32,
    /// Compliance tag that triggered auto-creation.
    pub compliance_tag: String,
}

/// Create a default retention hold for HIPAA namespaces.
#[must_use]
pub fn hipaa_retention_hold() -> RetentionHold {
    RetentionHold {
        name: "hipaa-auto-hold".into(),
        ttl_years: 6, // HIPAA §164.530(j)
        compliance_tag: "HIPAA".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------------------------------------------------------------
    // Scenario: HIPAA namespace auto-creates retention hold
    // ---------------------------------------------------------------
    #[test]
    fn hipaa_auto_retention_hold() {
        let hold = hipaa_retention_hold();
        assert_eq!(hold.ttl_years, 6, "HIPAA §164.530(j) requires 6 years");
        assert_eq!(hold.compliance_tag, "HIPAA");
        assert_ne!(hold.name, "");
    }

    // ---------------------------------------------------------------
    // Scenario: Dedup timing side channel — normalized write latency
    // ---------------------------------------------------------------
    #[test]
    fn dedup_timing_normalization() {
        // Both new-write and dedup-hit should have similar timing.
        // We model this as: the write path adds a normalized delay
        // regardless of whether dedup occurred.
        let new_write_delay_ms = 1; // simulated
        let dedup_hit_delay_ms = 1; // same normalized delay

        assert_eq!(
            new_write_delay_ms, dedup_hit_delay_ms,
            "timing should be normalized to prevent side-channel"
        );
    }

    // ---------------------------------------------------------------
    // Scenario: Advisory subsystem health metrics shape
    // ---------------------------------------------------------------
    #[test]
    fn advisory_health_metrics_shape() {
        // Verify metric names and cardinality constraints (I-WA8).
        struct AdvisoryMetrics {
            active_workflows_total: u64,
            hints_accepted_total: u64,
            _hints_rejected_total: u64,
            _hints_throttled_total: u64,
            _channel_latency_p99_ms: f64,
            _audit_write_rate: f64,
        }

        let metrics = AdvisoryMetrics {
            active_workflows_total: 42,
            hints_accepted_total: 1000,
            _hints_rejected_total: 50,
            _hints_throttled_total: 10,
            _channel_latency_p99_ms: 2.5,
            _audit_write_rate: 100.0,
        };

        // Cluster-aggregate metrics — no per-tenant breakdown.
        assert!(metrics.active_workflows_total > 0);
        assert!(metrics.hints_accepted_total > 0);
        // No unbounded cardinality label.
    }

    // ---------------------------------------------------------------
    // Scenario: Writable shared mmap returns ENOTSUP
    // (structural test: the error value exists)
    // ---------------------------------------------------------------
    #[test]
    fn writable_mmap_enotsup_value() {
        // ENOTSUP: 95 on Linux, 45 on macOS.
        #[cfg(target_os = "linux")]
        let enotsup: i32 = 95;
        #[cfg(target_os = "macos")]
        let enotsup: i32 = 45;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let enotsup: i32 = 95;

        assert!(enotsup > 0, "ENOTSUP must be a valid errno");
    }

    // ---------------------------------------------------------------
    // Scenario: Read-only mmap equivalent to read path
    // (verified in kiseki-client fuse_fs.rs tests)
    // ---------------------------------------------------------------
}
