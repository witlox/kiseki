//! The leader side of audit forwarding (D29a 2c-2, D38a, D38b S3d).
//!
//! A follower hands an audit event to the audit group's leader over the
//! management plane (`StorageAdminService.ForwardAuditEvent`). The leader:
//!
//! 1. requires an mTLS client certificate;
//! 2. reads exactly one fabric id from it (`unique_cluster_role_id`);
//! 3. binds that id to exactly one current voter
//!    (`kiseki_transport::fabric_binding`, D32a). An unbound caller never
//!    reaches the rate limiter, so it cannot create a bucket;
//! 4. answers UNAVAILABLE unless it leads the audit group. It never
//!    proxies: the origin is the immediate caller's identity, so a second
//!    hop would credit the record to the proxy;
//! 5. validates the fields, the event type through a closed enum;
//! 6. charges the origin's token bucket (D32b: 1000/s, burst 2000);
//! 7. appends with the bound origin and the caller's `origin_seq`.
//!
//! The store side is the [`AuditForwardSink`] trait. Its replicated
//! implementation lands with the store API (S3c); until step 2d swaps the
//! replicated group into the runtime, no production node mounts this.

// Nothing in production constructs the handler until step 2d, and the
// client-side conversions are first used by the forwarder (S3e). The
// tests below exercise every item.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use kiseki_audit::event::{AuditEvent, AuditEventType};
use kiseki_common::ids::{NodeId, OrgId, SequenceNumber};
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_proto::v1 as pb;
use tonic::Status;

/// D32b: sustained forwards per origin node per second.
pub const FORWARD_RATE_PER_SEC: u64 = 1000;
/// D32b: the burst an origin may spend at once.
pub const FORWARD_BURST: u64 = 2000;
/// Longest accepted `actor`, in bytes.
pub const MAX_ACTOR_BYTES: usize = 256;
/// Longest accepted `description`, in bytes.
pub const MAX_DESCRIPTION_BYTES: usize = 4096;
/// Longest accepted wall-clock timezone name, in bytes (review F1; IANA
/// names are far shorter).
pub const MAX_TIMEZONE_BYTES: usize = 64;

/// Who forwarded an event, as the leader authenticated and bound it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardOrigin {
    /// The voter the fabric id bound to.
    pub raft_id: u64,
    /// The authenticated fabric id (the node's host name, D32a).
    pub fabric_id: String,
}

/// Whether an append took effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Appended {
    /// Newly committed.
    Applied,
    /// The origin key was already committed: a retry.
    Duplicate,
}

/// Why the sink did not commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SinkError {
    /// Leadership moved before the append committed.
    NotLeader,
    /// No commit, for another reason.
    Unavailable(String),
}

/// The audit group, as the handler needs it.
#[async_trait::async_trait]
pub trait AuditForwardSink: Send + Sync {
    /// The group's current leader, if known.
    async fn current_leader(&self) -> Option<u64>;
    /// The current voters, as `(raft_id, "host:port")`.
    fn voters(&self) -> Vec<(u64, String)>;
    /// Commit `event` once per `(origin, origin_seq)`.
    async fn append_from(
        &self,
        origin: ForwardOrigin,
        origin_seq: u64,
        event: AuditEvent,
    ) -> Result<Appended, SinkError>;
}

/// One origin's token bucket, in milli-tokens.
#[derive(Clone, Debug)]
struct Bucket {
    milli: u64,
    last: Instant,
}

impl Bucket {
    fn full(now: Instant) -> Self {
        Self {
            milli: FORWARD_BURST * 1000,
            last: now,
        }
    }

    /// Refill for the time since the last call, capped at the burst, then
    /// spend one token if there is one.
    fn admit(&mut self, now: Instant) -> bool {
        let micros =
            u64::try_from(now.saturating_duration_since(self.last).as_micros()).unwrap_or(u64::MAX);
        // RATE tokens per second = RATE milli-tokens per millisecond.
        let refill = micros.saturating_mul(FORWARD_RATE_PER_SEC) / 1000;
        self.milli = self.milli.saturating_add(refill).min(FORWARD_BURST * 1000);
        // Never backwards (review F2): an older instant from a request that
        // reached the lock late refills nothing and keeps the clock.
        self.last = self.last.max(now);
        if self.milli >= 1000 {
            self.milli -= 1000;
            true
        } else {
            false
        }
    }
}

/// The per-origin rate limiter (D32b). A bucket is created only for a
/// caller that bound to a voter, and never pruned: their number is bounded by
/// the Raft ids that have ever bound on this leader. The limiter is per
/// leader instance, so an election hands every origin a fresh burst.
#[derive(Debug, Default)]
pub struct ForwardLimiter {
    buckets: std::sync::Mutex<HashMap<u64, Bucket>>,
}

impl ForwardLimiter {
    /// Charge one forward to `origin` at `now`.
    pub fn admit(&self, origin: u64, now: Instant) -> bool {
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        buckets
            .entry(origin)
            .or_insert_with(|| Bucket::full(now))
            .admit(now)
    }
}

/// The wire value for an event type. Exhaustive, so a new variant fails to
/// compile until it has a wire value.
#[must_use]
pub fn event_type_to_wire(t: &AuditEventType) -> pb::ForwardedAuditEventType {
    use pb::ForwardedAuditEventType as W;
    use AuditEventType as A;
    match t {
        A::KeyGeneration => W::KeyGeneration,
        A::KeyRotation => W::KeyRotation,
        A::KeyDestruction => W::KeyDestruction,
        A::KeyAccess => W::KeyAccess,
        A::ReEncryption => W::ReEncryption,
        A::DataRead => W::DataRead,
        A::DataWrite => W::DataWrite,
        A::DataDelete => W::DataDelete,
        A::AuthSuccess => W::AuthSuccess,
        A::AuthFailure => W::AuthFailure,
        A::TenantLifecycle => W::TenantLifecycle,
        A::AdminAction => W::AdminAction,
        A::PolicyChange => W::PolicyChange,
        A::MaintenanceMode => W::MaintenanceMode,
        A::AdvisoryWorkflow => W::AdvisoryWorkflow,
        A::AdvisoryHint => W::AdvisoryHint,
        A::AdvisoryBudgetExceeded => W::AdvisoryBudgetExceeded,
        A::SecurityDowngradeEnabled => W::SecurityDowngradeEnabled,
        A::NativeLease => W::NativeLease,
    }
}

/// The event type for a wire value. `None` for UNSPECIFIED or an unknown
/// value: the enum is closed, and nothing defaults to `AdminAction`.
#[must_use]
pub fn event_type_from_wire(raw: i32) -> Option<AuditEventType> {
    use pb::ForwardedAuditEventType as W;
    use AuditEventType as A;
    Some(match W::try_from(raw).ok()? {
        W::Unspecified => return None,
        W::KeyGeneration => A::KeyGeneration,
        W::KeyRotation => A::KeyRotation,
        W::KeyDestruction => A::KeyDestruction,
        W::KeyAccess => A::KeyAccess,
        W::ReEncryption => A::ReEncryption,
        W::DataRead => A::DataRead,
        W::DataWrite => A::DataWrite,
        W::DataDelete => A::DataDelete,
        W::AuthSuccess => A::AuthSuccess,
        W::AuthFailure => A::AuthFailure,
        W::TenantLifecycle => A::TenantLifecycle,
        W::AdminAction => A::AdminAction,
        W::PolicyChange => A::PolicyChange,
        W::MaintenanceMode => A::MaintenanceMode,
        W::AdvisoryWorkflow => A::AdvisoryWorkflow,
        W::AdvisoryHint => A::AdvisoryHint,
        W::AdvisoryBudgetExceeded => A::AdvisoryBudgetExceeded,
        W::SecurityDowngradeEnabled => A::SecurityDowngradeEnabled,
        W::NativeLease => A::NativeLease,
    })
}

/// The wire form of a timestamp (used by the forwarding client, S3e).
#[must_use]
pub fn timestamp_to_wire(ts: &DeltaTimestamp) -> pb::DeltaTimestamp {
    pb::DeltaTimestamp {
        hlc: Some(pb::HybridLogicalClock {
            physical_ms: ts.hlc.physical_ms,
            logical: ts.hlc.logical,
            node_id: ts.hlc.node_id.0,
        }),
        wall: Some(pb::WallTime {
            millis_since_epoch: ts.wall.millis_since_epoch,
            timezone: ts.wall.timezone.clone(),
        }),
        quality: match ts.quality {
            ClockQuality::Ntp => pb::ClockQuality::Ntp,
            ClockQuality::Ptp => pb::ClockQuality::Ptp,
            ClockQuality::Gps => pb::ClockQuality::Gps,
            ClockQuality::Unsync => pb::ClockQuality::Unsync,
        }
        .into(),
    }
}

/// A timestamp from the wire, with the HLC node id replaced by `origin`.
fn timestamp_from_wire(ts: &pb::DeltaTimestamp, origin: u64) -> Option<DeltaTimestamp> {
    let hlc = ts.hlc.as_ref()?;
    let wall = ts.wall.as_ref()?;
    if wall.timezone.len() > MAX_TIMEZONE_BYTES {
        return None;
    }
    let quality = match pb::ClockQuality::try_from(ts.quality).ok()? {
        pb::ClockQuality::Unspecified => return None,
        pb::ClockQuality::Ntp => ClockQuality::Ntp,
        pb::ClockQuality::Ptp => ClockQuality::Ptp,
        pb::ClockQuality::Gps => ClockQuality::Gps,
        pb::ClockQuality::Unsync => ClockQuality::Unsync,
    };
    Some(DeltaTimestamp {
        hlc: HybridLogicalClock {
            physical_ms: hlc.physical_ms,
            logical: hlc.logical,
            node_id: NodeId(origin),
        },
        wall: WallTime {
            millis_since_epoch: wall.millis_since_epoch,
            timezone: wall.timezone.clone(),
        },
        quality,
    })
}

/// The leader-side handler.
pub struct AuditForwardHandler {
    sink: Arc<dyn AuditForwardSink>,
    self_id: u64,
    production: bool,
    limiter: ForwardLimiter,
}

impl AuditForwardHandler {
    /// A handler for the node `self_id`. `production` applies D32a's
    /// refusal of IP identities.
    #[must_use]
    pub fn new(sink: Arc<dyn AuditForwardSink>, self_id: u64, production: bool) -> Self {
        Self {
            sink,
            self_id,
            production,
            limiter: ForwardLimiter::default(),
        }
    }

    /// Handle one forward from the caller whose leaf certificate is `leaf`.
    ///
    /// # Errors
    /// `PERMISSION_DENIED` for a caller that is not exactly one bound voter;
    /// `UNAVAILABLE` when not the leader or the append did not commit;
    /// `INVALID_ARGUMENT` for a malformed request; `RESOURCE_EXHAUSTED` over
    /// the origin's rate.
    pub async fn handle(
        &self,
        leaf: Option<&[u8]>,
        req: pb::ForwardAuditEventRequest,
        now: Instant,
    ) -> Result<pb::ForwardAuditEventResponse, Status> {
        use kiseki_transport::roles::{unique_cluster_role_id, ROLE_FABRIC};
        let denied = |why: String| Status::permission_denied(format!("ForwardAuditEvent: {why}"));
        // 1–3: exactly one fabric id, bound to exactly one current voter.
        let leaf = leaf.ok_or_else(|| denied("an mTLS client certificate is required".into()))?;
        let fabric_id = unique_cluster_role_id(leaf, ROLE_FABRIC)
            .ok_or_else(|| denied("the certificate names no unique fabric id".into()))?;
        let raft_id = kiseki_transport::fabric_binding::bind_fabric_identity(
            &fabric_id,
            &self.sink.voters(),
            self.production,
        )
        .map_err(|e| denied(e.to_string()))?;
        // 4: the leader appends; anyone else refuses, and never proxies.
        if self.sink.current_leader().await != Some(self.self_id) {
            return Err(Status::unavailable(
                "ForwardAuditEvent: this node is not the audit-group leader",
            ));
        }
        // 5: validate.
        let invalid = |why: &str| Status::invalid_argument(format!("ForwardAuditEvent: {why}"));
        let event_type =
            event_type_from_wire(req.event_type).ok_or_else(|| invalid("unknown event type"))?;
        let tenant_id = match req.tenant_id.len() {
            0 => None,
            16 => {
                let mut b = [0u8; 16];
                b.copy_from_slice(&req.tenant_id);
                Some(OrgId(uuid::Uuid::from_bytes(b)))
            }
            _ => return Err(invalid("a tenant id is empty or 16 bytes")),
        };
        if req.actor.len() > MAX_ACTOR_BYTES {
            return Err(invalid("actor too long"));
        }
        if req.description.len() > MAX_DESCRIPTION_BYTES {
            return Err(invalid("description too long"));
        }
        let timestamp = req
            .timestamp
            .as_ref()
            .and_then(|ts| timestamp_from_wire(ts, raft_id))
            .ok_or_else(|| invalid("a complete timestamp is required"))?;
        // 6: the origin's rate (D32b).
        if !self.limiter.admit(raft_id, now) {
            return Err(Status::resource_exhausted(format!(
                "ForwardAuditEvent: origin {fabric_id} is over its forwarding rate"
            )));
        }
        // 7: append once per (origin, origin_seq).
        let event = AuditEvent {
            sequence: SequenceNumber(0),
            timestamp,
            event_type,
            tenant_id,
            actor: req.actor,
            description: req.description,
        };
        let origin = ForwardOrigin { raft_id, fabric_id };
        match self.sink.append_from(origin, req.origin_seq, event).await {
            Ok(Appended::Applied) => Ok(pb::ForwardAuditEventResponse { applied: true }),
            Ok(Appended::Duplicate) => Ok(pb::ForwardAuditEventResponse { applied: false }),
            Err(SinkError::NotLeader) => Err(Status::unavailable(
                "ForwardAuditEvent: leadership moved before the append committed",
            )),
            Err(SinkError::Unavailable(why)) => {
                Err(Status::unavailable(format!("ForwardAuditEvent: {why}")))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tonic::Code;

    struct FakeSink {
        leader: Option<u64>,
        voters: Vec<(u64, String)>,
        log: std::sync::Mutex<Vec<(ForwardOrigin, u64, AuditEvent)>>,
        fail: Option<SinkError>,
    }

    impl FakeSink {
        fn new(leader: Option<u64>) -> Self {
            Self {
                leader,
                voters: vec![
                    (1, "n1.example.org:9100".into()),
                    (2, "n2.example.org:9100".into()),
                    (3, "n3.example.org:9100".into()),
                ],
                log: std::sync::Mutex::new(Vec::new()),
                fail: None,
            }
        }
    }

    #[async_trait::async_trait]
    impl AuditForwardSink for FakeSink {
        async fn current_leader(&self) -> Option<u64> {
            self.leader
        }
        fn voters(&self) -> Vec<(u64, String)> {
            self.voters.clone()
        }
        async fn append_from(
            &self,
            origin: ForwardOrigin,
            origin_seq: u64,
            event: AuditEvent,
        ) -> Result<Appended, SinkError> {
            if let Some(e) = &self.fail {
                return Err(e.clone());
            }
            let mut log = self.log.lock().unwrap();
            if log
                .iter()
                .any(|(o, s, _)| o.raft_id == origin.raft_id && *s == origin_seq)
            {
                return Ok(Appended::Duplicate);
            }
            log.push((origin, origin_seq, event));
            Ok(Appended::Applied)
        }
    }

    fn cert(uris: &[&str], ous: &[&str]) -> Vec<u8> {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.subject_alt_names = uris
            .iter()
            .map(|u| rcgen::SanType::URI(rcgen::string::Ia5String::try_from(*u).unwrap()))
            .collect();
        for ou in ous {
            params
                .distinguished_name
                .push(rcgen::DnType::OrganizationalUnitName, *ou);
        }
        let key = rcgen::KeyPair::generate().unwrap();
        params.self_signed(&key).unwrap().der().to_vec()
    }

    fn fabric(id: &str) -> Vec<u8> {
        cert(&[&format!("spiffe://cluster/fabric/{id}")], &[])
    }

    fn request(seq: u64) -> pb::ForwardAuditEventRequest {
        pb::ForwardAuditEventRequest {
            origin_seq: seq,
            event_type: pb::ForwardedAuditEventType::KeyRotation.into(),
            tenant_id: vec![],
            actor: "ops".into(),
            description: "rotated".into(),
            timestamp: Some(pb::DeltaTimestamp {
                hlc: Some(pb::HybridLogicalClock {
                    physical_ms: 5,
                    logical: 1,
                    node_id: 99,
                }),
                wall: Some(pb::WallTime {
                    millis_since_epoch: 5,
                    timezone: "UTC".into(),
                }),
                quality: pb::ClockQuality::Ntp.into(),
            }),
        }
    }

    fn handler(sink: FakeSink, production: bool) -> (Arc<FakeSink>, AuditForwardHandler) {
        let sink = Arc::new(sink);
        let h = AuditForwardHandler::new(sink.clone(), 1, production);
        (sink, h)
    }

    #[test]
    fn every_event_type_round_trips_and_the_enum_is_closed() {
        let all = [
            AuditEventType::KeyGeneration,
            AuditEventType::KeyRotation,
            AuditEventType::KeyDestruction,
            AuditEventType::KeyAccess,
            AuditEventType::ReEncryption,
            AuditEventType::DataRead,
            AuditEventType::DataWrite,
            AuditEventType::DataDelete,
            AuditEventType::AuthSuccess,
            AuditEventType::AuthFailure,
            AuditEventType::TenantLifecycle,
            AuditEventType::AdminAction,
            AuditEventType::PolicyChange,
            AuditEventType::MaintenanceMode,
            AuditEventType::AdvisoryWorkflow,
            AuditEventType::AdvisoryHint,
            AuditEventType::AdvisoryBudgetExceeded,
            AuditEventType::SecurityDowngradeEnabled,
            AuditEventType::NativeLease,
        ];
        let mut wires = std::collections::HashSet::new();
        for t in &all {
            let w = event_type_to_wire(t) as i32;
            assert!(wires.insert(w), "{t:?} shares a wire value");
            assert_eq!(event_type_from_wire(w).as_ref(), Some(t));
        }
        assert_eq!(event_type_from_wire(0), None, "UNSPECIFIED");
        assert_eq!(event_type_from_wire(20), None, "unknown");
        assert_eq!(event_type_from_wire(-1), None, "negative");
    }

    #[test]
    fn the_bucket_admits_its_burst_then_refills_at_its_rate() {
        let limiter = ForwardLimiter::default();
        let t0 = Instant::now();
        let burst = (0..FORWARD_BURST + 10)
            .filter(|_| limiter.admit(7, t0))
            .count();
        assert_eq!(burst as u64, FORWARD_BURST);
        // 10 ms at 1000/s refills 10 tokens, and no more.
        let t1 = t0 + Duration::from_millis(10);
        let refilled = (0..50).filter(|_| limiter.admit(7, t1)).count();
        assert_eq!(refilled, 10);
        // A long pause refills to the burst, not beyond it.
        let t2 = t1 + Duration::from_secs(3600);
        let capped = (0..FORWARD_BURST + 10)
            .filter(|_| limiter.admit(7, t2))
            .count();
        assert_eq!(capped as u64, FORWARD_BURST);
        // Origins do not share a bucket.
        assert!(limiter.admit(8, t2));
    }

    #[tokio::test]
    async fn a_bound_voter_commits_with_its_authenticated_origin() {
        let (sink, h) = handler(FakeSink::new(Some(1)), true);
        let now = Instant::now();
        let r = h
            .handle(Some(&fabric("n2.example.org")), request(42), now)
            .await
            .unwrap();
        assert!(r.applied);
        let r = h
            .handle(Some(&fabric("n2.example.org")), request(42), now)
            .await
            .unwrap();
        assert!(
            !r.applied,
            "a retry with the same origin key is a duplicate"
        );
        let log = sink.log.lock().unwrap();
        assert_eq!(log.len(), 1);
        let (origin, seq, ev) = &log[0];
        assert_eq!(
            origin,
            &ForwardOrigin {
                raft_id: 2,
                fabric_id: "n2.example.org".into()
            }
        );
        assert_eq!(*seq, 42);
        assert_eq!(ev.event_type, AuditEventType::KeyRotation);
        assert_eq!(
            ev.timestamp.hlc.node_id,
            NodeId(2),
            "the HLC node id is the bound origin, not the request's"
        );
        assert_eq!(ev.tenant_id, None);
        assert_eq!(ev.actor, "ops");
        // Review F3: everything else the emitter sent is kept as sent.
        assert_eq!(ev.description, "rotated");
        assert_eq!(ev.timestamp.hlc.physical_ms, 5);
        assert_eq!(ev.timestamp.hlc.logical, 1);
        assert_eq!(ev.timestamp.wall.millis_since_epoch, 5);
        assert_eq!(ev.timestamp.wall.timezone, "UTC");
        assert_eq!(ev.timestamp.quality, ClockQuality::Ntp);
    }

    /// Review F3: each clock quality maps to itself, and the wire form
    /// round-trips apart from the HLC node id.
    #[test]
    fn timestamps_round_trip_with_the_origin_as_hlc_node() {
        for quality in [
            ClockQuality::Ntp,
            ClockQuality::Ptp,
            ClockQuality::Gps,
            ClockQuality::Unsync,
        ] {
            let ts = DeltaTimestamp {
                hlc: HybridLogicalClock {
                    physical_ms: 11,
                    logical: 3,
                    node_id: NodeId(99),
                },
                wall: WallTime {
                    millis_since_epoch: 12,
                    timezone: "Europe/Zurich".into(),
                },
                quality,
            };
            let back = timestamp_from_wire(&timestamp_to_wire(&ts), 4).unwrap();
            assert_eq!(back.hlc.node_id, NodeId(4));
            assert_eq!(back.quality, quality);
            assert_eq!((back.hlc.physical_ms, back.hlc.logical), (11, 3));
            assert_eq!(back.wall, ts.wall);
        }
    }

    /// Review F2: a call carrying an older instant must not move the
    /// bucket's clock back, or the same interval is refilled twice.
    #[test]
    fn an_out_of_order_instant_does_not_refill_twice() {
        let limiter = ForwardLimiter::default();
        let t0 = Instant::now();
        while limiter.admit(7, t0) {}
        let t1 = t0 + Duration::from_secs(1);
        let mut admitted = 0;
        for _ in 0..20 {
            admitted += (0..2000).filter(|_| limiter.admit(7, t1)).count();
            admitted += usize::from(limiter.admit(7, t0));
        }
        assert!(
            admitted as u64 <= FORWARD_RATE_PER_SEC,
            "admitted {admitted} in one second"
        );
    }

    #[tokio::test]
    async fn callers_that_are_not_exactly_one_bound_voter_are_refused() {
        let (sink, h) = handler(FakeSink::new(Some(1)), true);
        let now = Instant::now();
        let tenant = cert(
            &["spiffe://kiseki/tenant/00000000-0000-0000-0000-0000000000a1"],
            &[],
        );
        let admin = cert(&[], &["admin"]);
        let two = cert(
            &[
                "spiffe://cluster/fabric/n2.example.org",
                "spiffe://cluster/fabric/n3.example.org",
            ],
            &[],
        );
        let unbound = fabric("n9.example.org");
        for (name, leaf) in [
            ("no certificate", None),
            ("tenant", Some(&tenant)),
            ("admin", Some(&admin)),
            ("two fabric ids", Some(&two)),
            ("not a voter", Some(&unbound)),
        ] {
            let err = h
                .handle(leaf.map(Vec::as_slice), request(1), now)
                .await
                .unwrap_err();
            assert_eq!(err.code(), Code::PermissionDenied, "{name}");
        }
        assert!(sink.log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_ip_identity_is_refused_in_production_only() {
        let mut sink = FakeSink::new(Some(1));
        sink.voters = vec![(1, "10.0.0.1:9100".into()), (2, "10.0.0.2:9100".into())];
        let voters = sink.voters.clone();
        let (_, prod) = handler(sink, true);
        let err = prod
            .handle(Some(&fabric("10.0.0.2")), request(1), Instant::now())
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied);
        let mut dev_sink = FakeSink::new(Some(1));
        dev_sink.voters = voters;
        let (_, dev) = handler(dev_sink, false);
        assert!(dev
            .handle(Some(&fabric("10.0.0.2")), request(1), Instant::now())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn a_non_leader_refuses_and_never_appends() {
        for leader in [Some(2), None] {
            let (sink, h) = handler(FakeSink::new(leader), true);
            let err = h
                .handle(Some(&fabric("n2.example.org")), request(1), Instant::now())
                .await
                .unwrap_err();
            assert_eq!(err.code(), Code::Unavailable, "{leader:?}");
            assert!(sink.log.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn malformed_requests_are_invalid_arguments() {
        let (sink, h) = handler(FakeSink::new(Some(1)), true);
        let leaf = fabric("n2.example.org");
        let mut cases = Vec::new();
        let mut r = request(1);
        r.event_type = 0;
        cases.push(("unspecified type", r));
        let mut r = request(1);
        r.event_type = 99;
        cases.push(("unknown type", r));
        let mut r = request(1);
        r.tenant_id = vec![1; 15];
        cases.push(("short tenant id", r));
        let mut r = request(1);
        r.actor = "a".repeat(MAX_ACTOR_BYTES + 1);
        cases.push(("long actor", r));
        let mut r = request(1);
        r.description = "d".repeat(MAX_DESCRIPTION_BYTES + 1);
        cases.push(("long description", r));
        let mut r = request(1);
        r.timestamp = None;
        cases.push(("no timestamp", r));
        let mut r = request(1);
        r.timestamp.as_mut().unwrap().quality = 0;
        cases.push(("unspecified clock quality", r));
        // Review F1: the timezone is bounded like the other strings.
        let mut r = request(1);
        r.timestamp
            .as_mut()
            .unwrap()
            .wall
            .as_mut()
            .unwrap()
            .timezone = "z".repeat(MAX_TIMEZONE_BYTES + 1);
        cases.push(("long timezone", r));
        for (name, r) in cases {
            let err = h.handle(Some(&leaf), r, Instant::now()).await.unwrap_err();
            assert_eq!(err.code(), Code::InvalidArgument, "{name}");
        }
        assert!(sink.log.lock().unwrap().is_empty());
        // At the limits, and with a 16-byte tenant id, it commits.
        let mut r = request(2);
        r.actor = "a".repeat(MAX_ACTOR_BYTES);
        r.description = "d".repeat(MAX_DESCRIPTION_BYTES);
        // Distinct bytes, so a byte-order slip shows (review F3).
        let bytes: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        r.tenant_id = bytes.to_vec();
        r.timestamp
            .as_mut()
            .unwrap()
            .wall
            .as_mut()
            .unwrap()
            .timezone = "z".repeat(MAX_TIMEZONE_BYTES);
        h.handle(Some(&leaf), r, Instant::now()).await.unwrap();
        let log = sink.log.lock().unwrap();
        assert_eq!(
            log[0].2.tenant_id.unwrap().0.to_string(),
            "00010203-0405-0607-0809-0a0b0c0d0e0f"
        );
    }

    #[tokio::test]
    async fn an_origin_over_its_rate_is_exhausted_and_others_are_not() {
        let (_, h) = handler(FakeSink::new(Some(1)), true);
        let now = Instant::now();
        let two = fabric("n2.example.org");
        for seq in 0..FORWARD_BURST {
            h.handle(Some(&two), request(seq), now).await.unwrap();
        }
        let err = h
            .handle(Some(&two), request(FORWARD_BURST), now)
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::ResourceExhausted);
        assert!(h
            .handle(Some(&fabric("n3.example.org")), request(0), now)
            .await
            .is_ok());
        // An unbound caller is refused before it reaches the limiter.
        let err = h
            .handle(Some(&fabric("n9.example.org")), request(0), now)
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied);
        assert_eq!(h.limiter.buckets.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_sink_that_does_not_commit_is_unavailable() {
        for fail in [
            SinkError::NotLeader,
            SinkError::Unavailable("quorum lost".into()),
        ] {
            let mut sink = FakeSink::new(Some(1));
            sink.fail = Some(fail.clone());
            let (_, h) = handler(sink, true);
            let err = h
                .handle(Some(&fabric("n2.example.org")), request(1), Instant::now())
                .await
                .unwrap_err();
            assert_eq!(err.code(), Code::Unavailable, "{fail:?}");
        }
    }
}
