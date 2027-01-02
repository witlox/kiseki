//! Key manager errors.

use kiseki_common::error::{KisekiError, PermanentError, RetriableError};
use kiseki_common::tenancy::KeyEpoch;

/// Errors from key manager operations.
#[derive(Debug, thiserror::Error)]
pub enum KeyManagerError {
    /// Requested epoch not found in the key store.
    #[error("epoch not found: {0:?}")]
    EpochNotFound(KeyEpoch),

    /// The epoch's key was destroyed by a cluster admin (ADR-003 Rev 3). Nobody has it.
    #[error("the key of this epoch was destroyed: {0:?}")]
    EpochDestroyed(KeyEpoch),

    /// Key generation failed (CSPRNG failure).
    #[error("key generation failed")]
    KeyGenerationFailed,

    /// Key manager is not healthy (quorum lost, initializing).
    #[error("key manager unavailable")]
    Unavailable,

    /// Rotation in progress — only one rotation at a time.
    #[error("rotation already in progress")]
    RotationInProgress,

    /// A tenant's key is not rotated; the text says why.
    #[error("not rotated: {0}")]
    RotationRefused(String),

    /// The key group was configured in a way it refuses to run, such
    /// as a multi-member group without mTLS (GH #109). Retrying cannot
    /// help; the configuration must change.
    #[error("key manager misconfigured: {0}")]
    Misconfigured(&'static str),

    /// The tenant has no keys in the tenant key group (GH #332).
    #[error("tenant has no keys")]
    TenantNotFound,

    /// The tenant was crypto-shredded; its keys are gone and the id
    /// cannot be re-created (I-K5, ADR-028).
    #[error("tenant keys were crypto-shredded")]
    TenantShredded,

    /// A break-glass shred step was refused (D26a); the text says why.
    #[error("break-glass shred refused: {0}")]
    ShredRefused(String),

    /// Epochs of the system key are not retired, or that is not cancelled
    /// (ADR-003 Rev 3); the text says why.
    #[error("not retired: {0}")]
    RetirementRefused(String),

    /// A step towards a key of the tenant's own was refused (ADR-028); the text says why.
    #[error("key of the tenant's own: {0}")]
    OwnKeyRefused(String),

    /// The tenant is to take a key of its own (ADR-028), and has none in force yet.
    #[error("the tenant takes a key of its own, and none is in force yet")]
    OwnKeyAwaited,
}

impl From<KeyManagerError> for KisekiError {
    fn from(e: KeyManagerError) -> Self {
        match e {
            KeyManagerError::Unavailable
            | KeyManagerError::RotationInProgress
            | KeyManagerError::OwnKeyAwaited => {
                KisekiError::Retriable(RetriableError::KeyManagerUnavailable)
            }
            KeyManagerError::EpochNotFound(epoch) | KeyManagerError::EpochDestroyed(epoch) => {
                KisekiError::Permanent(PermanentError::InvariantViolation(format!(
                    "epoch {epoch:?} not found"
                )))
            }
            KeyManagerError::KeyGenerationFailed => KisekiError::Permanent(
                PermanentError::InvariantViolation("key generation failed".into()),
            ),
            KeyManagerError::Misconfigured(why) => KisekiError::Permanent(
                PermanentError::InvariantViolation(format!("key manager misconfigured: {why}")),
            ),
            KeyManagerError::TenantNotFound => KisekiError::Permanent(
                PermanentError::InvariantViolation("tenant has no keys".into()),
            ),
            KeyManagerError::TenantShredded => KisekiError::Permanent(
                PermanentError::InvariantViolation("tenant keys were crypto-shredded".into()),
            ),
            KeyManagerError::ShredRefused(why) => KisekiError::Permanent(
                PermanentError::InvariantViolation(format!("break-glass shred refused: {why}")),
            ),
            KeyManagerError::RotationRefused(why) => KisekiError::Permanent(
                PermanentError::InvariantViolation(format!("not rotated: {why}")),
            ),
            KeyManagerError::RetirementRefused(why) => KisekiError::Permanent(
                PermanentError::InvariantViolation(format!("not retired: {why}")),
            ),
            KeyManagerError::OwnKeyRefused(why) => KisekiError::Permanent(
                PermanentError::InvariantViolation(format!("key of the tenant's own: {why}")),
            ),
        }
    }
}
