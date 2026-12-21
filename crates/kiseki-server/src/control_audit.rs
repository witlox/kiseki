//! I-A7: the one consumer of `kiseki_control::control_audit` (ADR-057 §2b's
//! single mapping, committed before the effect per D29d(d)).
//!
//! Every [`ControlAuditAction`] maps to an `AuditEventType` in one
//! exhaustive `match`, so a new action does not compile until it is mapped.

use std::sync::Arc;

use kiseki_audit::event::{AuditEvent, AuditEventType};
use kiseki_audit::AuditOps;
use kiseki_common::ids::{NodeId, SequenceNumber};
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_control::control_audit::{AuditPhase, ControlAuditAction, ControlAuditRecorder};
use kiseki_control::retention::DurableHoldScope;

/// Records control-plane actions in the cluster audit log through its
/// committed append.
pub(crate) struct ControlAuditLog {
    audit: Arc<dyn AuditOps + Send + Sync>,
    node_id: u64,
}

impl ControlAuditLog {
    pub(crate) fn new(audit: Arc<dyn AuditOps + Send + Sync>, node_id: u64) -> Self {
        Self { audit, node_id }
    }
}

/// The event an action's record is: type, tenant and description.
///
/// An org-scoped hold is attributed to the org, so the record lands in
/// that tenant's shard and its export. A namespace-scoped hold is
/// system-scoped with the namespace named: which tenant owns a namespace
/// is not resolved here (architect interim, 2026-12-21).
pub(crate) fn describe(
    action: &ControlAuditAction,
    phase: &AuditPhase,
) -> (AuditEventType, Option<kiseki_common::ids::OrgId>, String) {
    let outcome = match phase {
        AuditPhase::Requested => "requested".to_owned(),
        AuditPhase::Applied => "applied".to_owned(),
        // The registry errs both when it refused and when a committed
        // change was not confirmed in time (adversary review F2), so the
        // record does not claim the change did not happen.
        AuditPhase::Refused(why) => format!("failed, outcome unconfirmed: {why}"),
    };
    match action {
        ControlAuditAction::SetRetentionHold(h) => {
            let (tenant, scope) = match &h.scope {
                DurableHoldScope::Org(org) => (Some(*org), format!("org {}", org.0)),
                DurableHoldScope::Namespace(ns) => (None, format!("namespace {ns}")),
            };
            (
                AuditEventType::PolicyChange,
                tenant,
                format!(
                    "SetRetentionHold {} on {scope} (ttl {}s, reason {:?}): {outcome}",
                    h.hold_id, h.ttl_seconds, h.reason
                ),
            )
        }
        ControlAuditAction::ReleaseRetentionHold { hold_id, scope } => {
            // In the trail its hold was set in (review F3).
            let (tenant, on) = match scope {
                Some(DurableHoldScope::Org(org)) => (Some(*org), format!(" on org {}", org.0)),
                Some(DurableHoldScope::Namespace(ns)) => (None, format!(" on namespace {ns}")),
                None => (None, String::new()),
            };
            (
                AuditEventType::PolicyChange,
                tenant,
                format!("ReleaseRetentionHold {hold_id}{on}: {outcome}"),
            )
        }
    }
}

#[tonic::async_trait]
impl ControlAuditRecorder for ControlAuditLog {
    async fn commit(
        &self,
        actor: &str,
        action: &ControlAuditAction,
        phase: &AuditPhase,
    ) -> Result<(), tonic::Status> {
        let (event_type, tenant_id, description) = describe(action, phase);
        self.audit
            .append_committed(AuditEvent {
                sequence: SequenceNumber(0),
                timestamp: DeltaTimestamp {
                    hlc: HybridLogicalClock {
                        physical_ms: 0,
                        logical: 0,
                        node_id: NodeId(self.node_id),
                    },
                    wall: WallTime {
                        millis_since_epoch: 0,
                        timezone: "UTC".into(),
                    },
                    quality: ClockQuality::Ntp,
                },
                event_type,
                tenant_id,
                actor: actor.to_owned(),
                description,
                origin_node: None,
            })
            .await
            .map_err(|e| tonic::Status::unavailable(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_audit::store::{AuditLog, AuditQuery};
    use kiseki_common::ids::OrgId;
    use kiseki_control::retention::DurableHold;

    /// An org-scoped hold lands in that tenant's trail as a policy change.
    #[tokio::test]
    async fn an_org_hold_is_a_policy_change_in_the_tenant_trail() {
        let audit = Arc::new(AuditLog::new());
        let log = ControlAuditLog::new(Arc::clone(&audit) as Arc<dyn AuditOps + Send + Sync>, 1);
        let org = OrgId(uuid::Uuid::from_u128(7));
        let action = ControlAuditAction::SetRetentionHold(DurableHold {
            hold_id: "lit-1".into(),
            scope: DurableHoldScope::Org(org),
            ttl_seconds: 0,
            reason: "case 7".into(),
        });
        log.commit("CN=ops-alice", &action, &AuditPhase::Requested)
            .await
            .expect("committed");
        let tenant = audit.query(&AuditQuery {
            tenant_id: Some(org),
            from: SequenceNumber(0),
            limit: 10,
            event_type: None,
        });
        assert_eq!(tenant.len(), 1, "{tenant:?}");
        assert_eq!(tenant[0].event_type, AuditEventType::PolicyChange);
        assert_eq!(tenant[0].actor, "CN=ops-alice");
        assert!(
            tenant[0]
                .description
                .starts_with("SetRetentionHold lit-1 on org"),
            "{}",
            tenant[0].description
        );
    }

    /// Every phase and scope maps to a policy change with its own text, and
    /// an org hold's release lands in the tenant trail its set did.
    #[test]
    fn each_hold_action_is_described() {
        let org = OrgId(uuid::Uuid::from_u128(7));
        let ns_set = ControlAuditAction::SetRetentionHold(DurableHold {
            hold_id: "h".into(),
            scope: DurableHoldScope::Namespace("trials".into()),
            ttl_seconds: 5,
            reason: "r".into(),
        });
        assert_eq!(
            describe(&ns_set, &AuditPhase::Requested),
            (
                AuditEventType::PolicyChange,
                None,
                "SetRetentionHold h on namespace trials (ttl 5s, reason \"r\"): requested".into()
            )
        );
        let release = ControlAuditAction::ReleaseRetentionHold {
            hold_id: "h".into(),
            scope: Some(DurableHoldScope::Org(org)),
        };
        assert_eq!(
            describe(&release, &AuditPhase::Applied),
            (
                AuditEventType::PolicyChange,
                Some(org),
                format!("ReleaseRetentionHold h on org {}: applied", org.0)
            )
        );
        assert_eq!(
            describe(&release, &AuditPhase::Refused("timeout".into())).2,
            format!(
                "ReleaseRetentionHold h on org {}: failed, outcome unconfirmed: timeout",
                org.0
            )
        );
        let unknown = ControlAuditAction::ReleaseRetentionHold {
            hold_id: "h".into(),
            scope: None,
        };
        assert_eq!(
            describe(&unknown, &AuditPhase::Requested),
            (
                AuditEventType::PolicyChange,
                None,
                "ReleaseRetentionHold h: requested".into()
            )
        );
    }

    /// A log that cannot commit refuses, so the action is not taken.
    #[tokio::test]
    async fn a_refused_commit_is_an_error() {
        let log = ControlAuditLog::new(
            Arc::new(kiseki_audit::testing::RefusingAudit) as Arc<dyn AuditOps + Send + Sync>,
            1,
        );
        let action = ControlAuditAction::ReleaseRetentionHold {
            hold_id: "lit-1".into(),
            scope: None,
        };
        let err = log
            .commit("x", &action, &AuditPhase::Requested)
            .await
            .expect_err("refused");
        assert_eq!(err.code(), tonic::Code::Unavailable);
    }
}
