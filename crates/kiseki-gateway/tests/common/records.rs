//! An audit log.

use kiseki_control::control_audit::{AuditPhase, ControlAuditAction, ControlAuditRecorder};

/// The audit log takes everything.
pub struct Records;

#[async_trait::async_trait]
impl ControlAuditRecorder for Records {
    async fn commit(
        &self,
        _: &str,
        _: &ControlAuditAction,
        _: &AuditPhase,
    ) -> Result<(), tonic::Status> {
        Ok(())
    }
}
