//! The replicated audit log behind `AuditOps` (D29a step 2d-1).
//!
//! Writes go through the [`AuditForwarder`], so every record is committed
//! by the audit group's leader under this node's origin key, whichever node
//! leads. Reads serve this replica's applied state, which may trail the
//! leader; they are admin queries, not a commit path.
//!
//! Background records (`append`) go to one ordered committer per node
//! (2d-3b): a queue drained by a single task that commits each record with
//! no deadline, so call order is kept and nothing is dropped while the
//! process runs (D32b). A record refused for its content is replaced by a
//! visible substitute. Records still queued at shutdown are lost, and
//! their count is logged. The queue is unbounded (owed owner question D40).
//!
//! The adapter changes nothing in the event. The group's `append_from`
//! stamps a zero timestamp (ADR-057 §4) and records the origin from the
//! command, never from the event (D32c), on both paths.

use kiseki_audit::{audit_text, Reported};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use kiseki_audit::error::AuditError;
use kiseki_audit::raft::OpenRaftAuditStore;
use kiseki_audit::{AuditEvent, AuditOps, AuditQuery};
use kiseki_common::ids::{OrgId, SequenceNumber};

use crate::audit_forward::{
    AuditForwarder, ForwardFailure, MAX_ACTOR_BYTES, MAX_DESCRIPTION_BYTES,
};

/// `AuditOps` over the replicated audit group.
pub struct ReplicatedAudit {
    store: Arc<OpenRaftAuditStore>,
    forwarder: Arc<AuditForwarder>,
    queue: tokio::sync::mpsc::UnboundedSender<AuditEvent>,
    /// Background records accepted and not yet resolved (committed, or
    /// given up and logged).
    pending: Arc<AtomicUsize>,
}

impl ReplicatedAudit {
    /// Reads from `store`; writes through `forwarder`. Starts the
    /// background committer on the current tokio runtime.
    ///
    /// # Errors
    /// Called outside a tokio runtime (2d-1 review F8: it panicked).
    pub fn new(
        store: Arc<OpenRaftAuditStore>,
        forwarder: Arc<AuditForwarder>,
    ) -> Result<Self, String> {
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| "the replicated audit log needs a tokio runtime".to_owned())?;
        let (queue, rx) = tokio::sync::mpsc::unbounded_channel();
        let pending = Arc::new(AtomicUsize::new(0));
        runtime.spawn(committer(
            Arc::clone(&forwarder),
            Draining {
                rx,
                pending: Arc::clone(&pending),
            },
        ));
        Ok(Self {
            store,
            forwarder,
            queue,
            pending,
        })
    }

    /// Background records accepted and not yet resolved, the one being
    /// committed included.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::Relaxed)
    }
}

/// The committer's queue. If the task ends with records unresolved (the
/// runtime shutting down), their count is logged: they are lost.
struct Draining {
    rx: tokio::sync::mpsc::UnboundedReceiver<AuditEvent>,
    pending: Arc<AtomicUsize>,
}

impl Drop for Draining {
    fn drop(&mut self) {
        // Close first, so an append racing shutdown fails visibly instead
        // of landing in a buffer about to be dropped (2d-3b review F4).
        self.rx.close();
        let lost = self.pending.load(Ordering::Relaxed);
        if lost > 0 {
            tracing::error!(
                lost,
                "audit: background records were not committed before shutdown"
            );
        }
    }
}

/// Commit queued records one at a time, in order.
async fn committer(forwarder: Arc<AuditForwarder>, mut queue: Draining) {
    while let Some(event) = queue.rx.recv().await {
        commit_background(&forwarder, &event).await;
        queue.pending.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Commit one background record with no deadline. A record refused for its
/// content is replaced by a substitute that says so (2d-3a review F2):
/// "was not committed" when the forwarder's own check refused it before
/// any key, "may not have been committed" when a leader refused it, since
/// an earlier attempt may have reached another leader (2d-3b review F1).
async fn commit_background(forwarder: &AuditForwarder, event: &AuditEvent) {
    let (what, why) = match forwarder.commit_until_committed(event).await {
        Ok(_) => return,
        Err(ForwardFailure::Invalid(why)) => ("was not committed", why),
        Err(ForwardFailure::Refused(why)) => ("may not have been committed", why),
        Err(e) => {
            tracing::error!(
                error = ?e,
                event_type = ?event.event_type,
                "audit: a background record was not committed",
            );
            return;
        }
    };
    tracing::error!(
        reason = %why,
        event_type = ?event.event_type,
        "audit: a background record was refused; committing a substitute",
    );
    if let Err(e) = forwarder
        .commit_until_committed(&substitute_for(event, what, &why))
        .await
    {
        tracing::error!(error = ?e, "audit: the substitute record was not committed");
    }
}

/// A record that says `event` was not committed, and why. It keeps the
/// event's type and tenant, so the same filters find it.
fn substitute_for(event: &AuditEvent, what: &'static str, why: &str) -> AuditEvent {
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
    AuditEvent {
        sequence: SequenceNumber(0),
        // Zero: the group stamps it (ADR-057 §4).
        timestamp: DeltaTimestamp {
            hlc: HybridLogicalClock {
                physical_ms: 0,
                logical: 0,
                node_id: kiseki_common::ids::NodeId(0),
            },
            wall: WallTime {
                millis_since_epoch: 0,
                timezone: "UTC".into(),
            },
            quality: ClockQuality::Ntp,
        },
        event_type: event.event_type.clone(),
        tenant_id: event.tenant_id,
        actor: event.actor.clone().cut(MAX_ACTOR_BYTES),
        description: audit_text!["a record ", what, ": ", Reported(why)].cut(MAX_DESCRIPTION_BYTES),
        origin_node: None,
    }
}

impl AuditOps for ReplicatedAudit {
    /// The non-immediate class: queued for the ordered committer. A
    /// failure cannot be reported to the caller, so it is logged.
    fn append(&self, event: AuditEvent) {
        self.pending.fetch_add(1, Ordering::Relaxed);
        if let Err(lost) = self.queue.send(event) {
            self.pending.fetch_sub(1, Ordering::Relaxed);
            tracing::error!(
                event_type = ?lost.0.event_type,
                "audit: the background committer has stopped; a record was not committed",
            );
        }
    }

    fn is_replicated(&self) -> bool {
        true
    }

    fn voters(&self) -> Vec<u64> {
        let voters = self.store.voters().into_iter();
        voters.map(|(id, _)| id).collect()
    }

    fn query(&self, q: &AuditQuery) -> Vec<AuditEvent> {
        self.store.query(q)
    }

    fn query_told(&self, q: &AuditQuery) -> (Vec<AuditEvent>, u64) {
        self.store.query_told(q)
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
        (
            store.clone(),
            ReplicatedAudit::new(store, forwarder).unwrap(),
        )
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
            actor: audit_text![kiseki_audit::Principal(actor)],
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
        // Every node serves this log: the admin view reads one replica.
        assert!(audit.is_replicated());
    }

    /// `I-A8`: whoever reads through this is told what has left, or nothing seems to have happened.
    #[tokio::test]
    async fn a_reader_is_told_what_has_left_the_group() {
        use kiseki_audit::operations::ledger::{Change, WINDOW_MS};
        use kiseki_audit::operations::ship::HandOver;
        use kiseki_audit::raft::{Age, RemoveEvents, EVENTS_KEPT_MS};
        let (store, audit) = single_node().await;
        audit.append_committed(emitted("then")).await.unwrap();
        let (then, of) = (EVENTS_KEPT_MS, Some(OrgId(uuid::Uuid::from_u128(7))));
        let mark = then + WINDOW_MS;
        let over = mark + EVENTS_KEPT_MS;
        let remove = RemoveEvents {
            of,
            to_ms: mark,
            at_ms: over,
        };
        let steps = [
            (then, Age::Mark { at_ms: then }),
            (over, Age::Remove(remove)),
        ];
        let q = AuditQuery {
            tenant_id: of,
            from: SequenceNumber(0),
            limit: 10,
            event_type: None,
        };
        assert_eq!(audit.query_told(&q), (audit.query(&q), 0));
        for (number, (complete_to_ms, age)) in (1..).zip(steps) {
            for node in [3, 4] {
                let file = HandOver {
                    complete_to_ms,
                    segments: Vec::new(),
                    ..crate::operation_records::tests::file(node, number)
                };
                let taken = store.change_operations(Change::HandOver(file)).await;
                taken.unwrap();
            }
            assert!(store.age(age).await.unwrap());
        }
        assert_eq!(audit.query_told(&q), (Vec::new(), mark));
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

    async fn wait_for(store: &OpenRaftAuditStore, n: usize) {
        let started = std::time::Instant::now();
        while store.total_events() < n {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "never committed"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// `store`, but the first key's append is slow: an unordered committer
    /// would let later records commit first.
    struct SlowFirst(Arc<OpenRaftAuditStore>);

    #[async_trait::async_trait]
    impl AuditForwardSink for SlowFirst {
        async fn current_leader(&self) -> Option<u64> {
            self.0.current_leader().await
        }
        fn voters(&self) -> Vec<(u64, String)> {
            Vec::new()
        }
        async fn append_from(
            &self,
            o: ForwardOrigin,
            i: u64,
            q: u64,
            e: AuditEvent,
        ) -> Result<crate::audit_forward::Appended, SinkError> {
            if q == 1 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            AuditForwardSink::append_from(&*self.0, o, i, q, e).await
        }
    }

    /// 2d-3b: background records commit in call order (2d-1 review F8),
    /// even when an earlier one is slow.
    #[tokio::test]
    async fn background_records_commit_in_call_order() {
        let (store, _) = single_node().await;
        let forwarder = Arc::new(AuditForwarder::new(
            Arc::new(SlowFirst(store.clone())),
            Arc::new(NoTransport),
            origin(),
            Arc::new(kiseki_audit::origin::OriginSequence::new()),
            ForwardTiming::default(),
        ));
        let audit = ReplicatedAudit::new(store.clone(), forwarder).unwrap();
        let actors: Vec<String> = (0..5).map(|i| format!("a{i}")).collect();
        for a in &actors {
            audit.append(emitted(a));
        }
        wait_for(&store, actors.len()).await;
        let q = AuditQuery {
            tenant_id: Some(OrgId(uuid::Uuid::from_u128(7))),
            from: SequenceNumber(0),
            limit: 100,
            event_type: None,
        };
        let got: Vec<String> = audit
            .query(&q)
            .into_iter()
            .map(|e| e.actor.into_string())
            .collect();
        assert_eq!(got, actors);
        assert_eq!(audit.pending(), 0);
    }

    /// A group with no leader until `until`, then `store`.
    struct LeaderlessUntil(std::time::Instant, Arc<OpenRaftAuditStore>);

    #[async_trait::async_trait]
    impl AuditForwardSink for LeaderlessUntil {
        async fn current_leader(&self) -> Option<u64> {
            if std::time::Instant::now() < self.0 {
                None
            } else {
                self.1.current_leader().await
            }
        }
        fn voters(&self) -> Vec<(u64, String)> {
            Vec::new()
        }
        async fn append_from(
            &self,
            o: ForwardOrigin,
            i: u64,
            q: u64,
            e: AuditEvent,
        ) -> Result<crate::audit_forward::Appended, SinkError> {
            AuditForwardSink::append_from(&*self.1, o, i, q, e).await
        }
    }

    /// 2d-3b: a background record outlasts an outage longer than the
    /// immediate class's deadline; it is never given up (2d-1 review F3).
    #[tokio::test]
    async fn a_background_record_outlasts_the_deadline() {
        let (store, _) = single_node().await;
        let t = timing();
        let forwarder = Arc::new(AuditForwarder::new(
            Arc::new(LeaderlessUntil(
                std::time::Instant::now() + t.deadline * 2,
                store.clone(),
            )),
            Arc::new(NoTransport),
            origin(),
            Arc::new(kiseki_audit::origin::OriginSequence::new()),
            t,
        ));
        let audit = ReplicatedAudit::new(store.clone(), forwarder).unwrap();
        audit.append(emitted("patient"));
        wait_for(&store, 1).await;
        assert_eq!(store.total_events(), 1);
    }

    /// 2d-3b: a record refused for its content is replaced by a visible
    /// substitute with its type and tenant (2d-3a review F2).
    #[tokio::test]
    async fn a_refused_background_record_leaves_a_substitute() {
        let (store, audit) = single_node().await;
        let mut ev = emitted(&"é".repeat(MAX_ACTOR_BYTES)); // 2 bytes each: too long
        ev.event_type = AuditEventType::DataDelete;
        audit.append(ev);
        wait_for(&store, 1).await;
        let got = audit.tenant_export(OrgId(uuid::Uuid::from_u128(7)));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].event_type, AuditEventType::DataDelete);
        assert!(
            got[0].description.contains("not committed"),
            "{}",
            got[0].description
        );
        assert!(
            got[0].description.contains("actor too long"),
            "{}",
            got[0].description
        );
        assert!(got[0].actor.len() <= MAX_ACTOR_BYTES && got[0].actor.starts_with('é'));
    }

    /// Refuses every forward for its content, as a leader of another
    /// version might.
    struct RefusesContent;

    #[async_trait::async_trait]
    impl ForwardTransport for RefusesContent {
        async fn forward(
            &self,
            _: u64,
            _: kiseki_proto::v1::ForwardAuditEventRequest,
            _: Duration,
        ) -> Result<kiseki_proto::v1::ForwardAuditEventResponse, tonic::Status> {
            Err(tonic::Status::invalid_argument("unknown event type"))
        }
    }

    /// Node 2 leads for the first lookup, then `store` (node 1).
    struct RemoteThenLocal(std::sync::atomic::AtomicBool, Arc<OpenRaftAuditStore>);

    #[async_trait::async_trait]
    impl AuditForwardSink for RemoteThenLocal {
        async fn current_leader(&self) -> Option<u64> {
            if self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
                self.1.current_leader().await
            } else {
                Some(2)
            }
        }
        fn voters(&self) -> Vec<(u64, String)> {
            Vec::new()
        }
        async fn append_from(
            &self,
            o: ForwardOrigin,
            i: u64,
            q: u64,
            e: AuditEvent,
        ) -> Result<crate::audit_forward::Appended, SinkError> {
            AuditForwardSink::append_from(&*self.1, o, i, q, e).await
        }
    }

    /// 2d-3b review F1: a leader's content refusal ends the record's retry
    /// and leaves a substitute that says it may not have been committed,
    /// instead of blocking every later record.
    #[tokio::test]
    async fn a_leaders_content_refusal_leaves_a_hedged_substitute() {
        let (store, _) = single_node().await;
        let forwarder = Arc::new(AuditForwarder::new(
            Arc::new(RemoteThenLocal(
                std::sync::atomic::AtomicBool::new(false),
                store.clone(),
            )),
            Arc::new(RefusesContent),
            origin(),
            Arc::new(kiseki_audit::origin::OriginSequence::new()),
            ForwardTiming::default(),
        ));
        let audit = ReplicatedAudit::new(store.clone(), forwarder).unwrap();
        audit.append(emitted("skewed"));
        audit.append(emitted("next"));
        wait_for(&store, 2).await;
        let got = audit.tenant_export(OrgId(uuid::Uuid::from_u128(7)));
        assert!(
            got[0].description.contains("may not have been committed")
                && got[0].description.contains("unknown event type"),
            "{}",
            got[0].description
        );
        assert_eq!(got[1].actor, "next", "the next record was not blocked");
    }

    /// 2d-3b review F3 (M-c): the substitute is committed with no deadline
    /// too, through an outage longer than the immediate class's.
    #[tokio::test]
    async fn a_substitute_outlasts_the_deadline() {
        let (store, _) = single_node().await;
        let t = timing();
        let forwarder = Arc::new(AuditForwarder::new(
            Arc::new(LeaderlessUntil(
                std::time::Instant::now() + t.deadline * 2,
                store.clone(),
            )),
            Arc::new(NoTransport),
            origin(),
            Arc::new(kiseki_audit::origin::OriginSequence::new()),
            t,
        ));
        let audit = ReplicatedAudit::new(store.clone(), forwarder).unwrap();
        audit.append(emitted(&"x".repeat(MAX_ACTOR_BYTES + 1)));
        wait_for(&store, 1).await;
        assert_eq!(store.total_events(), 1);
    }

    /// 2d-3b review F3 (M-a): `pending` counts the record being committed.
    #[tokio::test]
    async fn pending_counts_the_record_in_flight() {
        let (store, _) = single_node().await;
        let forwarder = Arc::new(AuditForwarder::new(
            Arc::new(Leaderless),
            Arc::new(NoTransport),
            origin(),
            Arc::new(kiseki_audit::origin::OriginSequence::new()),
            timing(),
        ));
        let audit = ReplicatedAudit::new(store, forwarder).unwrap();
        audit.append(emitted("stuck"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(audit.pending(), 1);
    }

    /// 2d-3b review F3 (M-b): with the committer stopped, an append is
    /// refused and not counted as pending.
    #[test]
    fn with_the_committer_stopped_an_append_is_not_pending() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let audit = rt.block_on(async {
            let (store, _) = single_node().await;
            let f = Arc::new(AuditForwarder::new(
                Arc::new(Leaderless),
                Arc::new(NoTransport),
                origin(),
                Arc::new(kiseki_audit::origin::OriginSequence::new()),
                timing(),
            ));
            ReplicatedAudit::new(store, f).unwrap()
        });
        drop(rt); // the committer task ends with its runtime
        audit.append(emitted("late"));
        assert_eq!(audit.pending(), 0);
    }

    /// Captures this thread's log output.
    #[derive(Clone, Default)]
    struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Captured {
        fn install(&self) -> tracing::subscriber::DefaultGuard {
            let w = self.clone();
            tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(move || w.clone())
                    .with_ansi(false)
                    .finish(),
            )
        }
        fn text(&self) -> String {
            String::from_utf8_lossy(
                &self
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
            .into_owned()
        }
    }

    /// 2d-3b: records still queued at shutdown are lost, and the loss is
    /// logged with its count. Three records against a leaderless group:
    /// one in flight, two queued.
    #[test]
    fn records_lost_at_shutdown_are_logged_with_their_count() {
        let log = Captured::default();
        let _guard = log.install();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let audit = rt.block_on(async {
            let (store, _) = single_node().await;
            let f = Arc::new(AuditForwarder::new(
                Arc::new(Leaderless),
                Arc::new(NoTransport),
                origin(),
                Arc::new(kiseki_audit::origin::OriginSequence::new()),
                timing(),
            ));
            let audit = ReplicatedAudit::new(store, f).unwrap();
            for actor in ["a", "b", "c"] {
                audit.append(emitted(actor));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            audit
        });
        assert_eq!(audit.pending(), 3);
        drop(rt);
        let text = log.text();
        assert!(
            text.contains("were not committed before shutdown") && text.contains("lost=3"),
            "{text}"
        );
    }

    /// Node 2 always leads, so every record goes to the transport.
    struct AlwaysRemote;

    #[async_trait::async_trait]
    impl AuditForwardSink for AlwaysRemote {
        async fn current_leader(&self) -> Option<u64> {
            Some(2)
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
            Err(SinkError::NotLeader)
        }
    }

    /// 2d-3b: when the substitute is refused too, the failure is logged
    /// and the committer moves on to the next record.
    #[tokio::test]
    async fn a_refused_substitute_is_logged_and_does_not_block() {
        let log = Captured::default();
        let _guard = log.install();
        let (store, _) = single_node().await;
        let forwarder = Arc::new(AuditForwarder::new(
            Arc::new(AlwaysRemote),
            Arc::new(RefusesContent),
            origin(),
            Arc::new(kiseki_audit::origin::OriginSequence::new()),
            ForwardTiming::default(),
        ));
        let audit = ReplicatedAudit::new(store, forwarder).unwrap();
        audit.append(emitted("first"));
        audit.append(emitted("second"));
        let started = std::time::Instant::now();
        while audit.pending() > 0 {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the committer stalled"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let text = log.text();
        assert_eq!(
            text.matches("the substitute record was not committed")
                .count(),
            2,
            "{text}"
        );
    }

    /// 2d-1 review F8: outside a runtime the adapter is an error, not a
    /// panic.
    #[test]
    fn outside_a_runtime_it_is_an_error() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (store, forwarder) = rt.block_on(async {
            let (store, _) = single_node().await;
            let f = Arc::new(AuditForwarder::new(
                Arc::new(Leaderless),
                Arc::new(NoTransport),
                origin(),
                Arc::new(kiseki_audit::origin::OriginSequence::new()),
                timing(),
            ));
            (store, f)
        });
        assert!(ReplicatedAudit::new(store, forwarder).is_err());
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
        let audit = ReplicatedAudit::new(store, forwarder).unwrap();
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
        let audit = ReplicatedAudit::new(store, forwarder).unwrap();
        let started = std::time::Instant::now();
        assert!(matches!(
            audit.append_committed(emitted("refused")).await,
            Err(AuditError::Unavailable)
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(audit.total_events(), 0);
    }
}
