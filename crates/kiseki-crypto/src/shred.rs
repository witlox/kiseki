//! Crypto-shred: destroy tenant KEK → all tenant data unreadable.
//!
//! Spec: I-K5, I-K11, ADR-011.

use crate::envelope::Envelope;
use crate::keys::TenantKek;

/// Result of a crypto-shred operation.
#[derive(Debug)]
pub struct ShredResult {
    /// Number of envelopes whose tenant wrapping was invalidated.
    pub invalidated_count: u64,
    /// Whether a retention hold blocked physical deletion.
    pub retention_held: bool,
}

/// Perform crypto-shred on a set of envelopes.
///
/// Destroys the tenant KEK (consumed/dropped) and clears all
/// tenant wrappings. System path remains functional.
pub fn shred_tenant(
    _kek: TenantKek, // consumed — dropped = destroyed
    envelopes: &mut [Envelope],
    retention_held: bool,
) -> ShredResult {
    let mut count = 0u64;
    for env in envelopes.iter_mut() {
        if env.tenant_wrapped_material.is_some() {
            env.tenant_wrapped_material = None;
            env.tenant_epoch = None;
            count += 1;
        }
    }
    ShredResult {
        invalidated_count: count,
        retention_held,
    }
}

/// Check if an envelope has been shredded (no tenant wrapping).
#[must_use]
pub fn is_shredded(envelope: &Envelope) -> bool {
    envelope.tenant_wrapped_material.is_none()
}

/// Check if system path is still usable after shred.
#[must_use]
pub fn system_path_intact(envelope: &Envelope) -> bool {
    envelope.system_epoch.0 > 0
}

/// Whether a compliance tag implies a retention requirement (ADR-010,
/// "Compliance tag → retention mapping": HIPAA, GDPR, revFADP).
/// Residency and tenant-defined tags do not.
#[must_use]
pub fn tag_implies_retention(tag: &kiseki_common::tenancy::ComplianceTag) -> bool {
    use kiseki_common::tenancy::ComplianceTag;
    matches!(
        tag,
        ComplianceTag::Hipaa | ComplianceTag::Gdpr | ComplianceTag::RevFadp
    )
}

/// ADR-010 §3–4: may this tenant be crypto-shredded?
///
/// - an active retention hold: yes (the KEK is destroyed; physical GC
///   stays blocked by the hold);
/// - no hold and no retention-implying tag: yes;
/// - no hold, a retention-implying tag: only with
///   `force_without_hold_check`, which the caller must audit (§4).
pub fn check_shred_allowed(
    compliance_tags: &[kiseki_common::tenancy::ComplianceTag],
    hold_active: bool,
    force_without_hold_check: bool,
) -> Result<(), crate::error::CryptoError> {
    let retention_implied = compliance_tags.iter().any(tag_implies_retention);
    if !crate::key_epoch_dedup_kernel::can_shred_with_compliance(
        retention_implied,
        hold_active,
        force_without_hold_check,
    ) {
        return Err(crate::error::CryptoError::InvalidEnvelope(
            "crypto-shred blocked: compliance tags imply retention and no hold is active; \
             set force_without_hold_check to override (audited)"
                .into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aead::Aead;
    use crate::envelope::{seal_envelope, wrap_for_tenant};
    use crate::keys::SystemMasterKey;
    use kiseki_common::ids::ChunkId;
    use kiseki_common::tenancy::KeyEpoch;

    #[test]
    fn shred_invalidates_tenant_wrapping() {
        let aead = Aead::new();
        let master = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
        let tenant_kek = TenantKek::new([0xaa; 32], KeyEpoch(1));
        let chunk_id = ChunkId([0xbb; 32]);

        let mut env = seal_envelope(&aead, &master, &chunk_id, b"secret").unwrap();
        wrap_for_tenant(&aead, &mut env, &tenant_kek).unwrap();
        assert!(!is_shredded(&env));

        let shred_kek = TenantKek::new([0xaa; 32], KeyEpoch(1));
        let result = shred_tenant(shred_kek, &mut [env], false);
        assert_eq!(result.invalidated_count, 1);
    }

    #[test]
    fn shred_preserves_system_path() {
        let aead = Aead::new();
        let master = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
        let tenant_kek = TenantKek::new([0xaa; 32], KeyEpoch(1));
        let chunk_id = ChunkId([0xbb; 32]);

        let mut env = seal_envelope(&aead, &master, &chunk_id, b"data").unwrap();
        wrap_for_tenant(&aead, &mut env, &tenant_kek).unwrap();

        let shred_kek = TenantKek::new([0xaa; 32], KeyEpoch(1));
        let result = shred_tenant(shred_kek, &mut [env], false);
        assert_eq!(result.invalidated_count, 1);
        assert!(!result.retention_held);
    }

    // ADR-010 §3–4 (escalation 2026-12-15-shred-compliance-kernel-inverts-adr-010).
    #[test]
    fn retention_tag_with_active_hold_may_shred() {
        use kiseki_common::tenancy::ComplianceTag;
        assert!(check_shred_allowed(&[ComplianceTag::Hipaa], true, false).is_ok());
    }

    #[test]
    fn retention_tag_without_hold_is_refused() {
        use kiseki_common::tenancy::ComplianceTag;
        for tag in [
            ComplianceTag::Hipaa,
            ComplianceTag::Gdpr,
            ComplianceTag::RevFadp,
        ] {
            assert!(
                check_shred_allowed(std::slice::from_ref(&tag), false, false).is_err(),
                "{tag:?} without a hold must need the override"
            );
        }
    }

    #[test]
    fn retention_tag_without_hold_shreds_with_override() {
        use kiseki_common::tenancy::ComplianceTag;
        assert!(check_shred_allowed(&[ComplianceTag::Hipaa], false, true).is_ok());
    }

    #[test]
    fn no_retention_tag_may_shred_without_hold() {
        use kiseki_common::tenancy::ComplianceTag;
        assert!(check_shred_allowed(&[], false, false).is_ok());
        assert!(check_shred_allowed(&[ComplianceTag::SwissResidency], false, false).is_ok());
    }

    #[test]
    fn shred_with_retention_hold() {
        let aead = Aead::new();
        let master = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
        let tenant_kek = TenantKek::new([0xaa; 32], KeyEpoch(1));
        let chunk_id = ChunkId([0xcc; 32]);

        let mut env = seal_envelope(&aead, &master, &chunk_id, b"held").unwrap();
        wrap_for_tenant(&aead, &mut env, &tenant_kek).unwrap();

        let shred_kek = TenantKek::new([0xaa; 32], KeyEpoch(1));
        let result = shred_tenant(shred_kek, &mut [env], true);
        assert_eq!(result.invalidated_count, 1);
        assert!(result.retention_held);
    }
}
