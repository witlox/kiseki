//! Telemetry types for the advisory subsystem.
//!
//! What a caller is told is made in `served` (ADR-021 §12).

use std::collections::HashSet;

use crate::counting::Hinted;

// =============================================================================
// Locality classes (coarsely bucketed, I-WA5)
// =============================================================================

/// Locality class for telemetry — coarsely bucketed, no node/rack/device IDs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum LocalityClass {
    /// Data served from local node.
    LocalNode,
    /// Data served from same rack.
    LocalRack,
    /// Data served from same pool.
    SamePool,
    /// Data served from remote pool.
    Remote,
    /// Degraded (reconstructed from parity or fallback).
    Degraded,
}

// =============================================================================
// Telemetry channels
// =============================================================================

/// Available telemetry subscription channels.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum TelemetryChannel {
    /// Pool backpressure signals.
    Backpressure,
    /// Locality distribution for owned compositions.
    Locality,
    /// `QoS` headroom for the caller's workload.
    QosHeadroom,
    /// Own-hotspot detection for caller's compositions.
    OwnHotspot,
    /// Prefetch effectiveness.
    PrefetchEffectiveness,
}

// =============================================================================
// Stream warning kinds (bidi stream lifecycle)
// =============================================================================

/// Warning types emitted on the advisory bidi stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StreamWarningKind {
    /// Budget exceeded for sustained period.
    BudgetExceeded,
    /// Workflow TTL is about to expire.
    WorkflowTtlSoon,
    /// mTLS cert is near expiry.
    CertNearExpiry,
    /// Heartbeat keep-alive.
    Heartbeat,
    /// Subscription revoked due to policy narrowing.
    SubscriptionRevoked,
}

// =============================================================================
// Contention level (bucketed, I-WA5)
// =============================================================================

/// Contention level for own-hotspot telemetry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContentionLevel {
    /// Low contention.
    Low,
    /// Moderate contention.
    Moderate,
    /// Tight (high contention).
    Tight,
}

// =============================================================================
// Audit correlation (I-WA8)
// =============================================================================

/// Correlation fields for audit events.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuditCorrelation {
    /// Organization ID.
    pub org: String,
    /// Project ID.
    pub project: String,
    /// Workload ID.
    pub workload: String,
    /// Client ID.
    pub client_id: String,
    /// Workflow ID.
    pub workflow_id: String,
    /// Current phase ID.
    pub phase_id: u64,
}

// =============================================================================
// Phase summary event (I-WA13, ADR-021 section 9)
// =============================================================================

/// Phase summary audit event emitted on phase ring eviction.
#[derive(Clone, Debug)]
pub struct PhaseSummaryEvent {
    /// From phase ID.
    pub from_phase_id: u64,
    /// To phase ID.
    pub to_phase_id: u64,
    /// Log2-bucketed accepted hint count.
    pub hints_accepted_bucket: u32,
    /// Log2-bucketed rejected hint count.
    pub hints_rejected_bucket: u32,
    /// Log2-bucketed duration in milliseconds.
    pub duration_ms_bucket: u32,
}

impl PhaseSummaryEvent {
    /// Bucket a value into log2 buckets.
    #[must_use]
    pub fn log2_bucket(value: u64) -> u32 {
        if value == 0 {
            0
        } else {
            // 64 - leading_zeros gives the bit position of the highest set bit.
            // We want the bucket, so use that directly.
            64 - value.leading_zeros()
        }
    }

    /// Compute the padded wire size (fixed bucket for I-WA15).
    #[must_use]
    pub fn padded_wire_size(&self) -> usize {
        // Fixed 128-byte wire size regardless of content.
        128
    }
}

// =============================================================================
// Own-hotspot telemetry event
// =============================================================================

/// Own-hotspot telemetry event (caller's contended composition).
#[derive(Clone, Debug)]
pub struct OwnHotspotEvent {
    /// Composition ID experiencing contention.
    pub composition_id: String,
    /// Bucketed contention level.
    pub contention: ContentionLevel,
    /// Owning workload ID (for scoping validation).
    pub workload_id: String,
}

// =============================================================================
// Batched audit counter (I-WA8)
// =============================================================================

/// The hints of one workflow since they were last recorded.
#[derive(Clone, Debug, Default)]
pub struct BatchedAuditCounter {
    accepted: u64,
    throttled: u64,
    invalid: u64,
}

impl BatchedAuditCounter {
    /// One more hint.
    pub fn add(&mut self, hinted: Hinted) {
        let count = match hinted {
            Hinted::Accepted => &mut self.accepted,
            Hinted::Throttled => &mut self.throttled,
            Hinted::Invalid => &mut self.invalid,
        };
        *count = count.saturating_add(1);
    }

    /// How many there are of each kind that is to be recorded. It counts from 0 again.
    pub fn flush(&mut self) -> impl Iterator<Item = (Hinted, u64)> {
        use crate::telemetry_budget_kernel::batched_audit_should_emit;
        let all = std::mem::take(self);
        let refused = [
            (Hinted::Throttled, all.throttled),
            (Hinted::Invalid, all.invalid),
        ];
        let refused = refused
            .into_iter()
            .filter(|(_, n)| batched_audit_should_emit(0, *n));
        batched_audit_should_emit(all.accepted, 0)
            .then_some((Hinted::Accepted, all.accepted))
            .into_iter()
            .chain(refused)
    }
}

// =============================================================================
// Telemetry subscription tracking
// =============================================================================

/// Tracks active telemetry subscriptions for a workflow.
#[derive(Clone, Debug, Default)]
pub struct TelemetrySubscriptions {
    channels: HashSet<TelemetryChannel>,
}

impl TelemetrySubscriptions {
    /// Subscribe to a channel.
    pub fn subscribe(&mut self, channel: TelemetryChannel) {
        self.channels.insert(channel);
    }

    /// Unsubscribe from a channel.
    pub fn unsubscribe(&mut self, channel: TelemetryChannel) -> bool {
        self.channels.remove(&channel)
    }

    /// Check if subscribed to a channel.
    #[must_use]
    pub fn is_subscribed(&self, channel: &TelemetryChannel) -> bool {
        self.channels.contains(channel)
    }

    /// Get all active channels.
    #[must_use]
    pub fn active_channels(&self) -> Vec<TelemetryChannel> {
        self.channels.iter().copied().collect()
    }

    /// Revoke all subscriptions, returning the list that was revoked.
    pub fn revoke_all(&mut self) -> Vec<TelemetryChannel> {
        let revoked: Vec<_> = self.channels.iter().copied().collect();
        self.channels.clear();
        revoked
    }

    /// Revoke subscriptions for a specific pool (policy narrowing).
    /// In this stub, it revokes all subscriptions and returns them.
    pub fn revoke_for_pool(&mut self) -> Vec<TelemetryChannel> {
        self.revoke_all()
    }
}
