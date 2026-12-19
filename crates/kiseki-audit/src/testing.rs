//! Test doubles for audit-failure paths (feature `testing`).

use std::future::Future;
use std::pin::Pin;

use kiseki_common::ids::{OrgId, SequenceNumber};

use crate::error::AuditError;
use crate::event::AuditEvent;
use crate::store::{AuditOps, AuditQuery};

/// An audit store that refuses every committed append, as a replicated
/// log does without a quorum. Its fire-and-forget `append` drops the
/// event, and it holds nothing to query.
///
/// Used to show that an immediate-class operation is not performed when
/// its record cannot be committed (`theorem.md` §4 (A) route (a);
/// D29d(d), 2026-12-19).
pub struct RefusingAudit;

impl AuditOps for RefusingAudit {
    fn append(&self, _event: AuditEvent) {}

    fn query(&self, _q: &AuditQuery) -> Vec<AuditEvent> {
        Vec::new()
    }

    fn tip(&self, _tenant_id: Option<OrgId>) -> SequenceNumber {
        SequenceNumber(0)
    }

    fn total_events(&self) -> usize {
        0
    }

    fn tenant_export(&self, _tenant_id: OrgId) -> Vec<AuditEvent> {
        Vec::new()
    }

    fn append_committed<'a>(
        &'a self,
        _event: AuditEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), AuditError>> + Send + 'a>> {
        Box::pin(std::future::ready(Err(AuditError::Unavailable)))
    }
}
