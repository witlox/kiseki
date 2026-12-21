//! I-A7 policy changes on `ControlService`, recorded by route (a).
//!
//! `kiseki-control` may not depend on `kiseki-audit` (ADR-027, ADR-057,
//! `make arch-check`), so the recorder is injected, as the D28e
//! `RetentionHoldRegistry` is. The server implements it over the replicated
//! audit log's committed append.
//!
//! Ordering (D29d(d); `theorem.md` §4 (A), policy changes owed at once):
//! `Requested` is committed before the effect, and the effect is not
//! attempted if it cannot be. The outcome follows. ADR-057 §2b's
//! after-the-effect descriptor is not enough for an immediate class: a
//! crash between effect and record loses the record (architect verdict
//! 2026-12-21; ADR-057 amendment owed).

use crate::retention::DurableHold;

/// A control-plane action that must be recorded. One variant per audited
/// class; the server maps each to an `AuditEventType` in one exhaustive
/// `match`, so a new variant does not compile until it is mapped.
#[must_use]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlAuditAction {
    /// `SetRetentionHold` (a policy change).
    SetRetentionHold(DurableHold),
    /// `ReleaseRetentionHold` (a policy change).
    ReleaseRetentionHold {
        /// The released hold.
        hold_id: String,
        /// Its scope, as this node knew it before the release; `None` if
        /// unknown (no such hold here, or a lagging follower).
        scope: Option<crate::retention::DurableHoldScope>,
    },
    /// `CreateNamespace` (a topology change; owner decision R1 rev 4).
    CreateNamespace {
        /// The namespace being created.
        namespace_id: String,
        /// The tenant that owns it.
        tenant: kiseki_common::ids::OrgId,
        /// How many shards it is created with.
        shards: usize,
        /// Who proposed it: the admin topology route, or a gateway's
        /// first touch of a new namespace.
        via: &'static str,
    },
}

/// Which record of an action this is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuditPhase {
    /// Before the effect.
    Requested,
    /// The effect succeeded.
    Applied,
    /// The effect returned an error, with the reason. Not proof that it
    /// did not happen: the registry errs when a committed change was not
    /// confirmed on every node in time, so the record says "unconfirmed".
    Refused(String),
}

/// Commits control-plane audit records.
#[tonic::async_trait]
pub trait ControlAuditRecorder: Send + Sync {
    /// Commit one record, returning only once it is durable.
    ///
    /// # Errors
    /// Any `Status`; for `Requested` the caller then refuses the action.
    async fn commit(
        &self,
        actor: &str,
        action: &ControlAuditAction,
        phase: &AuditPhase,
    ) -> Result<(), tonic::Status>;
}

/// Run `effect` under audit: `Requested` first (refused with `UNAVAILABLE`
/// if it cannot commit), then the outcome. An outcome that fails to commit
/// is logged: the effect has happened, and the trail shows the request.
pub async fn audited<T, Fut>(
    recorder: &dyn ControlAuditRecorder,
    actor: &str,
    action: ControlAuditAction,
    effect: Fut,
) -> Result<T, tonic::Status>
where
    Fut: std::future::Future<Output = Result<T, tonic::Status>>,
{
    recorder
        .commit(actor, &action, &AuditPhase::Requested)
        .await
        .map_err(|e| {
            tonic::Status::unavailable(format!(
                "audit log: {}; {action:?} not attempted",
                e.message()
            ))
        })?;
    let result = effect.await;
    let phase = match &result {
        Ok(_) => AuditPhase::Applied,
        Err(s) => AuditPhase::Refused(s.message().to_owned()),
    };
    if let Err(e) = recorder.commit(actor, &action, &phase).await {
        tracing::warn!(
            error = %e,
            action = ?action,
            "audit: outcome record failed; the trail shows the request with no outcome",
        );
    }
    result
}
