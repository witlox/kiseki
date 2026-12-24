//! The native SAN interceptor's audit sink, backed by the cluster audit
//! log. Before 2026-12-19 the runtime passed `NullAuditSink`, so a native
//! connection refused at the proto-handler boundary left no record (I-NG7's
//! rejection half; I-A7's authentication failures).

use kiseki_audit::{audit_text, AuditText, Named, Principal, Reported};
use std::sync::Arc;

use kiseki_audit::event::{AuditEvent, AuditEventType};
use kiseki_gateway::native::san_interceptor::AuditSink;

/// Records each native security failure as an `AuthFailure` in the
/// system audit shard: the presented credential named no tenant, so no
/// tenant shard can be chosen.
pub(crate) struct AuditLogSink {
    audit: Arc<dyn kiseki_audit::AuditOps + Send + Sync>,
    node_id: u64,
}

impl AuditLogSink {
    pub(crate) fn new(audit: Arc<dyn kiseki_audit::AuditOps + Send + Sync>, node_id: u64) -> Self {
        Self { audit, node_id }
    }
}

impl AuditLogSink {
    fn record(&self, actor: &str, description: AuditText) {
        self.audit.append(AuditEvent {
            sequence: kiseki_common::ids::SequenceNumber(0),
            timestamp: kiseki_common::time::DeltaTimestamp {
                hlc: kiseki_common::time::HybridLogicalClock {
                    physical_ms: 0,
                    logical: 0,
                    node_id: kiseki_common::ids::NodeId(self.node_id),
                },
                wall: kiseki_common::time::WallTime {
                    millis_since_epoch: 0,
                    timezone: "UTC".into(),
                },
                quality: kiseki_common::time::ClockQuality::Ntp,
            },
            event_type: AuditEventType::AuthFailure,
            tenant_id: None,
            actor: audit_text![Principal(actor)],
            description,
            origin_node: None,
        });
    }
}

impl AuditSink for AuditLogSink {
    fn emit_security_failure(&self, reason: &str, peer_principal: Option<&str>) {
        self.record(
            peer_principal.unwrap_or("unidentified"),
            audit_text![
                "native data path refused at the SAN interceptor: ",
                Reported(reason)
            ],
        );
    }

    /// The actor stays `unidentified`, as on the gRPC path. The listener
    /// and the peer address go in the description: an address is not a
    /// principal.
    fn emit_security_failure_at(&self, reason: &str, listener: &str, peer_addr: &str) {
        self.record(
            "unidentified",
            audit_text![
                "native ",
                Named(listener),
                " listener refused peer ",
                Principal(peer_addr),
                ": ",
                Reported(reason)
            ],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_audit::store::{AuditLog, AuditOps, AuditQuery};

    /// A refused native connection leaves an `AuthFailure` record naming
    /// the reason; with no extracted principal the actor is
    /// `unidentified`.
    #[test]
    fn a_refused_native_connection_is_recorded() {
        let log = Arc::new(AuditLog::new());
        let sink = AuditLogSink::new(Arc::clone(&log) as Arc<dyn AuditOps + Send + Sync>, 3);
        sink.emit_security_failure("CLIENT_CERT_MISSING", None);
        let events = log.query(&AuditQuery {
            tenant_id: None,
            from: kiseki_common::ids::SequenceNumber(0),
            limit: 10,
            event_type: Some(AuditEventType::AuthFailure),
        });
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].actor, "unidentified");
        assert!(events[0].description.ends_with("CLIENT_CERT_MISSING"));
    }

    /// A framed-listener refusal records the same actor as the gRPC path,
    /// with the listener and the peer address in the description only.
    #[test]
    fn a_framed_refusal_keeps_the_address_out_of_the_actor() {
        let log = Arc::new(AuditLog::new());
        let sink = AuditLogSink::new(Arc::clone(&log) as Arc<dyn AuditOps + Send + Sync>, 3);
        sink.emit_security_failure_at("NOT_A_TENANT_IDENTITY", "tcp-framed", "10.0.0.9");
        let events = log.query(&AuditQuery {
            tenant_id: None,
            from: kiseki_common::ids::SequenceNumber(0),
            limit: 10,
            event_type: Some(AuditEventType::AuthFailure),
        });
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].actor, "unidentified");
        assert_eq!(
            events[0].description,
            "native tcp-framed listener refused peer 10.0.0.9: NOT_A_TENANT_IDENTITY"
        );
    }
}
