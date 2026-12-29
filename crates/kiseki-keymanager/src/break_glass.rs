//! D26a: a cluster admin's break-glass crypto-shred of a tenant.
//!
//! The tenant admin shreds its own tenant (`ShredTenantKeys`). A cluster
//! admin may shred one only by proposing it with a reason. It may run at
//! once if the tenant admin acknowledges it. Without an acknowledgement it
//! needs a second cluster admin's approval and a window, 24 h by default,
//! in which the tenant admin can object; an objection ends the request.
//!
//! A request lives in the tenant key group's Raft state, beside the keys,
//! so no relay decides that it may run: [`break_glass_shred_ready`] is
//! evaluated by the state machine when the execution entry is applied,
//! with the time the leader stamped on that entry.

use serde::{Deserialize, Serialize};

/// The tenant admin's answer to a break-glass request.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TenantResponse {
    /// The shred may run at once.
    Acknowledged,
    /// The shred may never run under this request.
    Objected,
}

/// A break-glass shred request, as recorded in the tenant key group.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BreakGlassShred {
    /// Request id, assigned in apply order.
    pub id: u64,
    /// Tenant to shred.
    pub tenant: uuid::Uuid,
    /// The proposer's reason (non-empty).
    pub reason: String,
    /// Admin identity of the proposer (`CN=…`).
    pub proposer: String,
    /// When the leader accepted the proposal, ms since the epoch.
    pub proposed_at_ms: u64,
    /// The objection window fixed at proposal, ms.
    pub window_ms: u64,
    /// Admin identity of the second admin, once approved.
    pub approver: Option<String>,
    /// The tenant admin's answer; the first one stands.
    pub response: Option<TenantResponse>,
    /// Whether the shred ran.
    pub executed: bool,
    /// It is to run whatever has to be retained (ADR-010 §4).
    #[serde(default)]
    pub without_hold_check: bool,
}

/// Whether a request may run now, and if not, why not.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Readiness {
    /// It may run. `acknowledged` is false for a force override: approved
    /// by a second admin and unanswered through the window.
    Ready {
        /// The tenant admin acknowledged it.
        acknowledged: bool,
    },
    /// Unacknowledged, and no second admin has approved it.
    AwaitingApproval,
    /// Approved and unanswered, but the window has not elapsed.
    AwaitingWindow {
        /// Time left, ms.
        remaining_ms: u64,
    },
    /// The tenant admin objected; it never runs.
    Objected,
    /// It already ran.
    Executed,
}

/// So long after its window a request may still be run. What was agreed to is
/// about the data of its time.
pub const RUNS_WITHIN_MS: u64 = 30 * 24 * 3600 * 1000;

/// Whether `req` is too old to run at `now_ms`.
#[must_use]
pub fn too_old(req: &BreakGlassShred, now_ms: u64) -> bool {
    let opened = req.proposed_at_ms.saturating_add(req.window_ms);
    now_ms > opened.saturating_add(RUNS_WITHIN_MS)
}

/// D26a's rule, the only place it is decided.
#[must_use]
pub fn break_glass_shred_ready(req: &BreakGlassShred, now_ms: u64) -> Readiness {
    if req.executed {
        return Readiness::Executed;
    }
    match req.response {
        Some(TenantResponse::Objected) => return Readiness::Objected,
        Some(TenantResponse::Acknowledged) => return Readiness::Ready { acknowledged: true },
        None => {}
    }
    if req.approver.is_none() {
        return Readiness::AwaitingApproval;
    }
    let opens = req.proposed_at_ms.saturating_add(req.window_ms);
    if now_ms < opens {
        return Readiness::AwaitingWindow {
            remaining_ms: opens - now_ms,
        };
    }
    Readiness::Ready {
        acknowledged: false,
    }
}

impl std::fmt::Display for Readiness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ready { acknowledged: true } => write!(f, "ready (acknowledged)"),
            Self::Ready {
                acknowledged: false,
            } => write!(f, "ready (force override)"),
            Self::AwaitingApproval => write!(
                f,
                "not acknowledged by the tenant admin and not approved by a second cluster admin"
            ),
            Self::AwaitingWindow { remaining_ms } => write!(
                f,
                "approved, but the tenant admin's objection window has {}s left",
                remaining_ms.div_ceil(1000)
            ),
            Self::Objected => write!(f, "the tenant admin objected"),
            Self::Executed => write!(f, "already executed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req() -> BreakGlassShred {
        BreakGlassShred {
            id: 1,
            tenant: uuid::Uuid::from_u128(7),
            reason: "court order".into(),
            proposer: "CN=alice".into(),
            proposed_at_ms: 1_000,
            window_ms: 500,
            approver: None,
            response: None,
            executed: false,
            without_hold_check: false,
        }
    }

    #[test]
    fn an_acknowledgement_runs_at_once_without_a_second_admin() {
        let mut r = req();
        r.response = Some(TenantResponse::Acknowledged);
        assert_eq!(
            break_glass_shred_ready(&r, 0),
            Readiness::Ready { acknowledged: true }
        );
    }

    #[test]
    fn without_an_answer_it_needs_a_second_admin_and_the_window() {
        let mut r = req();
        assert_eq!(
            break_glass_shred_ready(&r, 10_000),
            Readiness::AwaitingApproval,
            "the window alone is not enough"
        );
        r.approver = Some("CN=bob".into());
        assert_eq!(
            break_glass_shred_ready(&r, 1_499),
            Readiness::AwaitingWindow { remaining_ms: 1 }
        );
        assert_eq!(
            break_glass_shred_ready(&r, 1_500),
            Readiness::Ready {
                acknowledged: false
            }
        );
    }

    #[test]
    fn an_objection_and_an_execution_are_final() {
        let mut r = req();
        r.approver = Some("CN=bob".into());
        r.response = Some(TenantResponse::Objected);
        assert_eq!(break_glass_shred_ready(&r, u64::MAX), Readiness::Objected);
        r.response = Some(TenantResponse::Acknowledged);
        r.executed = true;
        assert_eq!(break_glass_shred_ready(&r, u64::MAX), Readiness::Executed);
    }

    #[test]
    fn a_window_that_overflows_never_opens_early() {
        let mut r = req();
        r.approver = Some("CN=bob".into());
        r.proposed_at_ms = u64::MAX - 10;
        r.window_ms = 100;
        assert!(matches!(
            break_glass_shred_ready(&r, u64::MAX - 1),
            Readiness::AwaitingWindow { .. }
        ));
    }

    #[test]
    fn a_request_is_too_old_a_month_after_its_window() {
        let req = req();
        let opened = req.proposed_at_ms + req.window_ms;
        assert!(!too_old(&req, opened + RUNS_WITHIN_MS));
        assert!(too_old(&req, opened + RUNS_WITHIN_MS + 1));
    }

    #[test]
    fn a_request_from_before_the_override_existed_has_none() {
        let mut old = serde_json::to_value(BreakGlassShred {
            without_hold_check: true,
            ..req()
        })
        .unwrap();
        let kept: BreakGlassShred = serde_json::from_value(old.clone()).unwrap();
        assert!(kept.without_hold_check, "a snapshot keeps it");
        old.as_object_mut().unwrap().remove("without_hold_check");
        let read: BreakGlassShred = serde_json::from_value(old).unwrap();
        assert!(!read.without_hold_check);
    }
}
