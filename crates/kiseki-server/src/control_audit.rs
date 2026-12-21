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
        // A topology change (route (a), R1 rev 4), in the owning tenant's
        // trail: `A_export` (`TheoremClauses.lean`) requires every event
        // touching tenant t to be recoverable from t's export, and a
        // namespace's shards are t's (`ShardId := TenantId × Nat`).
        ControlAuditAction::CreateNamespace {
            namespace_id,
            tenant,
            shards,
            via,
        } => (
            AuditEventType::AdminAction,
            Some(*tenant),
            format!("CreateNamespace {namespace_id} ({shards} shards, via {via}): {outcome}"),
        ),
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

/// The error a non-leader returns for an audited control-plane write. It
/// names the forward so callers that retry on the leader (HTTP 421) still do.
pub(crate) const NOT_LEADER: &str =
    "not the control-plane leader: forward request to the leader; not attempted";

/// I-A7, route (a) for a topology change (owner decision R1 rev 4): commit
/// `requested` before `submit` runs, and refuse without running it if that
/// record cannot commit; record the outcome after.
///
/// Only the control-plane leader records and submits. A non-leader's write
/// would be refused by Raft anyway, so it is refused here first, unrecorded:
/// nothing was attempted. With no recorder (tests, a node with no audit log)
/// `submit` runs unrecorded.
///
/// # Errors
/// [`NOT_LEADER`]; `audit log: …; … not attempted` if `requested` does not
/// commit; otherwise `submit`'s error.
pub(crate) async fn topology_change_audited<T, F, Fut>(
    recorder: Option<&dyn ControlAuditRecorder>,
    leads: bool,
    actor: &str,
    action: ControlAuditAction,
    submit: F,
) -> Result<T, std::io::Error>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T, std::io::Error>>,
{
    let Some(recorder) = recorder else {
        return submit().await;
    };
    if !leads {
        return Err(std::io::Error::other(NOT_LEADER));
    }
    kiseki_control::control_audit::audited(recorder, actor, action, async {
        submit()
            .await
            .map_err(|e| tonic::Status::internal(e.to_string()))
    })
    .await
    .map_err(|s| std::io::Error::other(s.message().to_owned()))
}

#[cfg(test)]
mod topology_audit_tests {
    use super::*;
    use kiseki_common::ids::OrgId;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    /// Records each phase; fails every commit when `fail` is set.
    #[derive(Default)]
    struct Phases {
        seen: Mutex<Vec<AuditPhase>>,
        fail: bool,
    }

    #[tonic::async_trait]
    impl ControlAuditRecorder for Phases {
        async fn commit(
            &self,
            _: &str,
            _: &ControlAuditAction,
            phase: &AuditPhase,
        ) -> Result<(), tonic::Status> {
            if self.fail {
                return Err(tonic::Status::unavailable("down"));
            }
            self.seen.lock().unwrap().push(phase.clone());
            Ok(())
        }
    }

    fn action() -> ControlAuditAction {
        ControlAuditAction::CreateNamespace {
            namespace_id: "ns".into(),
            tenant: OrgId(uuid::Uuid::from_u128(1)),
            shards: 1,
            via: "test",
        }
    }

    /// I-A7: the record is committed before the change is proposed.
    #[tokio::test]
    async fn a_topology_change_is_recorded_before_and_after() {
        let rec = Phases::default();
        let ran = AtomicBool::new(false);
        let r = topology_change_audited(Some(&rec), true, "admin", action(), || async {
            assert_eq!(*rec.seen.lock().unwrap(), vec![AuditPhase::Requested]);
            ran.store(true, Ordering::SeqCst);
            Ok::<u32, std::io::Error>(7)
        })
        .await;
        assert_eq!(r.unwrap(), 7);
        assert!(ran.load(Ordering::SeqCst));
        assert_eq!(
            *rec.seen.lock().unwrap(),
            vec![AuditPhase::Requested, AuditPhase::Applied]
        );
    }

    /// I-A7 route (a): a change the audit log cannot record is not made.
    #[tokio::test]
    async fn a_topology_change_the_audit_log_cannot_record_is_not_proposed() {
        let rec = Phases {
            fail: true,
            ..Phases::default()
        };
        let ran = AtomicBool::new(false);
        let r = topology_change_audited(Some(&rec), true, "admin", action(), || async {
            ran.store(true, Ordering::SeqCst);
            Ok::<(), std::io::Error>(())
        })
        .await;
        let e = r.expect_err("must refuse");
        assert!(e.to_string().contains("audit log"), "{e}");
        assert!(!ran.load(Ordering::SeqCst), "the change was proposed");
    }

    /// A non-leader neither records nor proposes, and says to forward.
    #[tokio::test]
    async fn a_non_leader_refuses_unrecorded_and_names_the_forward() {
        let rec = Phases::default();
        let ran = AtomicBool::new(false);
        let r = topology_change_audited(Some(&rec), false, "admin", action(), || async {
            ran.store(true, Ordering::SeqCst);
            Ok::<(), std::io::Error>(())
        })
        .await;
        assert!(r
            .expect_err("must refuse")
            .to_string()
            .contains("forward request to"));
        assert!(!ran.load(Ordering::SeqCst));
        assert!(rec.seen.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_audit::store::{AuditLog, AuditQuery};
    use kiseki_common::ids::OrgId;
    use kiseki_control::retention::DurableHold;

    /// I-A7: a namespace creation is a topology change in its owner's
    /// trail, so it is in that tenant's export (`A_export`).
    #[test]
    fn a_namespace_creation_is_recorded_in_its_tenants_trail() {
        let tenant = OrgId(uuid::Uuid::from_u128(7));
        let action = ControlAuditAction::CreateNamespace {
            namespace_id: "ns-1".into(),
            tenant,
            shards: 3,
            via: "admin topology route",
        };
        let (ty, t, d) = describe(&action, &AuditPhase::Requested);
        assert_eq!(ty, AuditEventType::AdminAction);
        assert_eq!(t, Some(tenant));
        assert_eq!(
            d,
            "CreateNamespace ns-1 (3 shards, via admin topology route): requested"
        );
    }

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
