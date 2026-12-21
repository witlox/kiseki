//! The replicated audit log behind `AuditOps` (D29a step 2d-1).
//!
//! Writes go through the [`AuditForwarder`], so every record is committed
//! by the audit group's leader under this node's origin key, whichever node
//! leads. Reads serve this replica's applied state, which may trail the
//! leader; they are admin queries, not a commit path.
//!
//! The adapter changes nothing in the event. The group's `append_from`
//! stamps a zero timestamp (ADR-057 §4) and records the origin from the
//! command, never from the event (D32c), on both paths.

use std::sync::Arc;

use kiseki_audit::error::AuditError;
use kiseki_audit::raft::OpenRaftAuditStore;
use kiseki_audit::{AuditEvent, AuditOps, AuditQuery};
use kiseki_common::ids::{OrgId, SequenceNumber};

use crate::audit_forward::AuditForwarder;

/// `AuditOps` over the replicated audit group.
#[allow(dead_code)] // First production caller: step 2d-3 (runtime wiring).
pub struct ReplicatedAudit {
    store: Arc<OpenRaftAuditStore>,
    forwarder: Arc<AuditForwarder>,
    runtime: tokio::runtime::Handle,
}

#[allow(dead_code)] // First production caller: step 2d-3 (runtime wiring).
impl ReplicatedAudit {
    /// Reads from `store`; writes through `forwarder`. Must be called
    /// inside a tokio runtime, which `append` spawns onto.
    #[must_use]
    pub fn new(store: Arc<OpenRaftAuditStore>, forwarder: Arc<AuditForwarder>) -> Self {
        Self {
            store,
            forwarder,
            runtime: tokio::runtime::Handle::current(),
        }
    }
}

impl AuditOps for ReplicatedAudit {
    /// The non-immediate class: committed in the background. A failure
    /// cannot be reported to the caller, so it is logged.
    fn append(&self, event: AuditEvent) {
        let forwarder = Arc::clone(&self.forwarder);
        self.runtime.spawn(async move {
            if let Err(e) = forwarder.commit(&event).await {
                tracing::error!(
                    error = ?e,
                    event_type = ?event.event_type,
                    "audit: a background record was not committed",
                );
            }
        });
    }

    fn query(&self, q: &AuditQuery) -> Vec<AuditEvent> {
        self.store.query(q)
    }

    fn tip(&self, tenant_id: Option<OrgId>) -> SequenceNumber {
        self.store.tip(tenant_id)
    }

    fn total_events(&self) -> usize {
        self.store.total_events()
    }

    fn tenant_export(&self, tenant_id: OrgId) -> Vec<AuditEvent> {
        self.store.tenant_export(tenant_id)
    }

    /// The immediate class (I-A1 route (a)): resolves once the group has
    /// committed the record. A duplicate is a commit an earlier attempt
    /// made. Anything else fails, and the caller aborts its effect.
    fn append_committed<'a>(
        &'a self,
        event: AuditEvent,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AuditError>> + Send + 'a>>
    {
        Box::pin(async move {
            self.forwarder
                .commit(&event)
                .await
                .map(|_| ())
                .map_err(|e| {
                    tracing::warn!(error = ?e, "audit: an immediate record was not committed");
                    AuditError::from(e)
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit_forward::{
        AuditForwardSink, ForwardOrigin, ForwardTiming, ForwardTransport, SinkError,
    };
    use kiseki_audit::AuditEventType;
    use kiseki_common::ids::NodeId;
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
    use std::time::Duration;

    /// A transport no single-node test should reach.
    struct NoTransport;

    #[async_trait::async_trait]
    impl ForwardTransport for NoTransport {
        async fn forward(
            &self,
            _: u64,
            _: kiseki_proto::v1::ForwardAuditEventRequest,
            _: Duration,
        ) -> Result<kiseki_proto::v1::ForwardAuditEventResponse, tonic::Status> {
            Err(tonic::Status::unavailable("no transport in this test"))
        }
    }

    /// A group whose leader is this node and already holds every key: an
    /// earlier attempt committed it.
    struct AlreadyCommitted;

    #[async_trait::async_trait]
    impl AuditForwardSink for AlreadyCommitted {
        async fn current_leader(&self) -> Option<u64> {
            Some(1)
        }
        fn voters(&self) -> Vec<(u64, String)> {
            Vec::new()
        }
        async fn append_from(
            &self,
            _: ForwardOrigin,
            _: u64,
            _: u64,
            _: AuditEvent,
        ) -> Result<crate::audit_forward::Appended, SinkError> {
            Ok(crate::audit_forward::Appended::Duplicate)
        }
    }

    /// A group with no leader: nothing ever commits.
    struct Leaderless;

    #[async_trait::async_trait]
    impl AuditForwardSink for Leaderless {
        async fn current_leader(&self) -> Option<u64> {
            None
        }
        fn voters(&self) -> Vec<(u64, String)> {
            Vec::new()
        }
        async fn append_from(
            &self,
            _: ForwardOrigin,
            _: u64,
            _: u64,
            _: AuditEvent,
        ) -> Result<crate::audit_forward::Appended, SinkError> {
            Err(SinkError::Unavailable("leaderless".into()))
        }
    }

    fn origin() -> ForwardOrigin {
        ForwardOrigin {
            raft_id: 1,
            fabric_id: "n1.example.org".into(),
        }
    }

    fn timing() -> ForwardTiming {
        ForwardTiming {
            deadline: Duration::from_millis(200),
            attempt_timeout: Duration::from_millis(50),
            backoff: Duration::from_millis(5),
        }
    }

    /// One elected single-node group, read and written through the adapter.
    async fn single_node() -> (Arc<OpenRaftAuditStore>, ReplicatedAudit) {
        let mut peers = std::collections::BTreeMap::new();
        peers.insert(1, "n1.example.org:9103".to_owned());
        let store = Arc::new(OpenRaftAuditStore::new(1, &peers, None).await.unwrap());
        let started = std::time::Instant::now();
        while store.current_leader().await != Some(1) {
            assert!(started.elapsed() < Duration::from_secs(10), "not elected");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let forwarder = Arc::new(AuditForwarder::new(
            store.clone(),
            Arc::new(NoTransport),
            origin(),
            Arc::new(kiseki_audit::origin::OriginSequence::new()),
            ForwardTiming::default(),
        ));
        (store.clone(), ReplicatedAudit::new(store, forwarder))
    }

    /// An emitter's event: zero timestamp, a stray origin, a tenant.
    fn emitted(actor: &str) -> AuditEvent {
        AuditEvent {
            sequence: SequenceNumber(0),
            timestamp: DeltaTimestamp {
                hlc: HybridLogicalClock {
                    physical_ms: 0,
                    logical: 0,
                    node_id: NodeId(0),
                },
                wall: WallTime {
                    millis_since_epoch: 0,
                    timezone: "UTC".into(),
                },
                quality: ClockQuality::Ntp,
            },
            event_type: AuditEventType::AdminAction,
            tenant_id: Some(OrgId(uuid::Uuid::from_u128(7))),
            actor: actor.into(),
            description: "2d-1".into(),
            origin_node: Some("forged.example.org".into()),
        }
    }

    /// `append_committed` resolves only once the group holds the record,
    /// stamped, under this node's origin, and readable through the adapter.
    #[tokio::test]
    async fn an_immediate_record_is_committed_before_it_resolves() {
        let (_store, audit) = single_node().await;
        audit.append_committed(emitted("now")).await.unwrap();
        // No waiting: this node leads, and the commit resolved after its
        // apply. A follower's replica may still trail at this point.
        let tenant = OrgId(uuid::Uuid::from_u128(7));
        let got = audit.tenant_export(tenant);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].actor, "now");
        assert_ne!(
            got[0].timestamp.hlc.physical_ms, 0,
            "a zero time is stamped"
        );
        assert_eq!(got[0].timestamp.hlc.node_id, NodeId(1));
        // The tenant export omits the origin (D39d); the admin query shows
        // the group's, never the emitter's (D32c).
        assert_eq!(got[0].origin_node, None);
        let q = AuditQuery {
            tenant_id: Some(tenant),
            from: SequenceNumber(0),
            limit: 10,
            event_type: None,
        };
        let queried = audit.query(&q);
        assert_eq!(queried[0].origin_node.as_deref(), Some("n1.example.org"));
        assert_eq!(audit.total_events(), 1);
        assert_eq!(audit.tip(Some(tenant)), queried[0].sequence);
    }

    /// A background record is committed too, though nothing waits for it.
    #[tokio::test]
    async fn a_background_record_is_committed() {
        let (store, audit) = single_node().await;
        audit.append(emitted("later"));
        let started = std::time::Instant::now();
        while store.total_events() == 0 {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "never committed"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(audit.total_events(), 1);
    }

    /// A duplicate is a commit an earlier attempt made, so the effect may
    /// proceed (2d-1 review F9).
    #[tokio::test]
    async fn a_duplicate_counts_as_committed() {
        let (store, _) = single_node().await;
        let forwarder = Arc::new(AuditForwarder::new(
            Arc::new(AlreadyCommitted),
            Arc::new(NoTransport),
            origin(),
            Arc::new(kiseki_audit::origin::OriginSequence::new()),
            timing(),
        ));
        let audit = ReplicatedAudit::new(store, forwarder);
        assert!(audit.append_committed(emitted("again")).await.is_ok());
    }

    /// With no leader, `append_committed` fails within the deadline, so the
    /// audited effect is not attempted (I-A1).
    #[tokio::test]
    async fn without_a_commit_the_immediate_path_fails() {
        let (store, _) = single_node().await;
        let forwarder = Arc::new(AuditForwarder::new(
            Arc::new(Leaderless),
            Arc::new(NoTransport),
            origin(),
            Arc::new(kiseki_audit::origin::OriginSequence::new()),
            timing(),
        ));
        let audit = ReplicatedAudit::new(store, forwarder);
        let started = std::time::Instant::now();
        assert!(matches!(
            audit.append_committed(emitted("refused")).await,
            Err(AuditError::Unavailable)
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(audit.total_events(), 0);
    }
}
